use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::eval_suite::error::{EvalResult, EvalSuiteError};
use crate::eval_suite::transcript::{TrialExecutionResult, TrialOutcomeStatus};

/// Unbiased Codex / HumanEval `pass@k` estimator: `1 - C(n - c, k) / C(n, k)`.
///
/// Probability that at least 1 out of `k` independent samples passes, given `c` passes out of `n` trials (`n >= k >= 1`).
pub fn estimate_pass_at_k(n: usize, c: usize, k: usize) -> EvalResult<f64> {
    if k == 0 || n == 0 || k > n || c > n {
        return Err(EvalSuiteError::Statistics {
            reason: format!(
                "invalid pass@k parameters: require 1 <= k <= n and c <= n, got n={n}, c={c}, k={k}"
            ),
        });
    }
    if n - c < k {
        return Ok(1.0);
    }
    if c == 0 {
        return Ok(0.0);
    }

    // Product form: C(n - c, k) / C(n, k) = prod_{i=0..k-1} (n - c - i) / (n - i)
    // Computed in log space when k is large to avoid underflow/precision loss.
    let mut log_fail_prob = 0.0_f64;
    for i in 0..k {
        let num = (n - c - i) as f64;
        let den = (n - i) as f64;
        log_fail_prob += (num / den).ln();
    }
    Ok((1.0 - log_fail_prob.exp()).clamp(0.0, 1.0))
}

/// `tau-bench` reliability metric `pass^k` (empirical power estimator): `(c / n)^k`.
///
/// Estimates the probability that an agent succeeds consistently across *all* `k` user attempts with replacement.
pub fn estimate_pass_power_k(n: usize, c: usize, k: usize) -> EvalResult<f64> {
    if n == 0 || k == 0 || c > n {
        return Err(EvalSuiteError::Statistics {
            reason: format!(
                "invalid pass^k parameters: require n >= 1, k >= 1, c <= n, got n={n}, c={c}, k={k}"
            ),
        });
    }
    let p = c as f64 / n as f64;
    Ok(p.powi(k as i32).clamp(0.0, 1.0))
}

/// Unbiased hypergeometric `pass^k` without-replacement estimator: `C(c, k) / C(n, k)`.
///
/// Probability that all `k` draws without replacement from `n` trials are passes (`1 <= k <= n`).
pub fn estimate_unbiased_all_pass_k(n: usize, c: usize, k: usize) -> EvalResult<f64> {
    if k == 0 || n == 0 || k > n || c > n {
        return Err(EvalSuiteError::Statistics {
            reason: format!(
                "invalid unbiased pass^k parameters: require 1 <= k <= n and c <= n, got n={n}, c={c}, k={k}"
            ),
        });
    }
    if c < k {
        return Ok(0.0);
    }
    if c == n {
        return Ok(1.0);
    }
    let mut log_all_pass = 0.0_f64;
    for i in 0..k {
        let num = (c - i) as f64;
        let den = (n - i) as f64;
        log_all_pass += (num / den).ln();
    }
    Ok(log_all_pass.exp().clamp(0.0, 1.0))
}

/// Wilson score binomial confidence interval `(lower, upper)` for `successes` out of `trials`.
///
/// Default `z = 1.959963984540054` corresponds to a 95% two-sided confidence interval.
pub fn wilson_confidence_interval(successes: usize, trials: usize, z: f64) -> (f64, f64) {
    if trials == 0 {
        return (0.0, 0.0);
    }
    let n = trials as f64;
    let p_hat = (successes.min(trials) as f64) / n;
    let z2 = z * z;
    let denom = 1.0 + z2 / n;
    let center = (p_hat + z2 / (2.0 * n)) / denom;
    let half_width = (z / denom) * ((p_hat * (1.0 - p_hat) / n) + (z2 / (4.0 * n * n))).sqrt();
    (
        (center - half_width).clamp(0.0, 1.0),
        (center + half_width).clamp(0.0, 1.0),
    )
}

/// Binary Shannon entropy `H(p)` in `[0.0, 1.0]` measuring trial-to-trial outcome flakiness (`1.0` when `p = 0.5`).
pub fn outcome_flakiness_entropy(successes: usize, trials: usize) -> f64 {
    if trials == 0 || successes == 0 || successes >= trials {
        return 0.0;
    }
    let p = successes as f64 / trials as f64;
    let q = 1.0 - p;
    (-(p * p.log2() + q * q.log2())).clamp(0.0, 1.0)
}

/// Distribution percentiles and dispersion summary for latency or cost series.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DistributionSummary {
    pub count: usize,
    pub min: f64,
    pub max: f64,
    pub mean: f64,
    pub std_dev: f64,
    pub p50: f64,
    pub p90: f64,
    pub p95: f64,
    pub p99: f64,
}

impl DistributionSummary {
    pub fn from_samples(samples: &[f64]) -> Self {
        let mut clean: Vec<f64> = samples.iter().copied().filter(|v| v.is_finite()).collect();
        if clean.is_empty() {
            return Self::default();
        }
        clean.sort_by(|a, b| a.total_cmp(b));
        let n = clean.len();
        let mean = clean.iter().sum::<f64>() / n as f64;
        let variance = if n > 1 {
            clean.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / (n - 1) as f64
        } else {
            0.0
        };
        Self {
            count: n,
            min: clean[0],
            max: clean[n - 1],
            mean,
            std_dev: variance.sqrt(),
            p50: quantile_sorted(&clean, 0.50),
            p90: quantile_sorted(&clean, 0.90),
            p95: quantile_sorted(&clean, 0.95),
            p99: quantile_sorted(&clean, 0.99),
        }
    }
}

fn quantile_sorted(sorted: &[f64], q: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    if sorted.len() == 1 {
        return sorted[0];
    }
    let clamped = q.clamp(0.0, 1.0);
    let pos = clamped * (sorted.len() - 1) as f64;
    let lo = pos.floor() as usize;
    let hi = pos.ceil() as usize;
    if lo == hi {
        sorted[lo]
    } else {
        let frac = pos - lo as f64;
        sorted[lo] * (1.0 - frac) + sorted[hi] * frac
    }
}

/// Per-(task, variant) reliability estimators across `n` repeated trials.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TaskReliabilityMetrics {
    pub task_id: String,
    pub variant_id: String,
    pub total_trials: usize,
    pub passed_trials: usize,
    pub mean_score: f64,
    pub pass_at_1: f64,
    /// Present whenever `total_trials >= k` for `k in {1, 2, 3, 5, 8, 10}`.
    pub pass_at_k: BTreeMap<usize, f64>,
    /// `tau-bench` empirical `(c / n)^k` for `k in {1, 2, 3, 5, 8}`.
    pub pass_power_k: BTreeMap<usize, f64>,
    /// Unbiased `C(c, k) / C(n, k)` when `total_trials >= k`.
    pub unbiased_pass_all_k: BTreeMap<usize, f64>,
    pub wilson_95_ci: (f64, f64),
    pub flakiness_entropy: f64,
    pub avg_tool_calls: f64,
    pub avg_tokens: f64,
    pub total_cost_usd: f64,
    pub latency_ms: DistributionSummary,
}

/// Aggregate variant-level reliability across all tasks in an evaluation suite.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VariantReliabilitySummary {
    pub variant_id: String,
    pub task_count: usize,
    pub total_trials: usize,
    pub passed_trials: usize,
    pub macro_pass_at_1: f64,
    pub macro_pass_at_k: BTreeMap<usize, f64>,
    pub macro_pass_power_k: BTreeMap<usize, f64>,
    pub micro_wilson_95_ci: (f64, f64),
    pub mean_flakiness_entropy: f64,
    pub total_tokens: u64,
    pub total_cost_usd: f64,
    pub latency_ms: DistributionSummary,
    pub status_counts: BTreeMap<String, usize>,
}

/// Top-level benchmark suite statistical report summarizing all variants, tasks, and failure modes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BenchmarkSuiteReport {
    pub suite_id: String,
    pub total_trials: usize,
    pub passed_trials: usize,
    pub overall_pass_rate: f64,
    pub overall_wilson_95_ci: (f64, f64),
    pub total_tokens: u64,
    pub total_cost_usd: f64,
    pub latency_ms: DistributionSummary,
    pub per_task_metrics: Vec<TaskReliabilityMetrics>,
    pub per_variant_summaries: Vec<VariantReliabilitySummary>,
}

impl BenchmarkSuiteReport {
    pub fn from_trial_results(suite_id: &str, results: &[TrialExecutionResult]) -> Self {
        const Z_95: f64 = 1.959_963_984_540_054;
        const K_BUCKETS: [usize; 6] = [1, 2, 3, 5, 8, 10];
        const POWER_BUCKETS: [usize; 5] = [1, 2, 3, 5, 8];

        let total_trials = results.len();
        let passed_trials = results.iter().filter(|r| r.summary.passed).count();
        let overall_pass_rate = if total_trials == 0 {
            0.0
        } else {
            passed_trials as f64 / total_trials as f64
        };
        let overall_wilson_95_ci = wilson_confidence_interval(passed_trials, total_trials, Z_95);

        let all_latencies: Vec<f64> = results
            .iter()
            .map(|r| r.transcript.total_wall_latency_ms)
            .collect();
        let total_tokens: u64 = results
            .iter()
            .map(|r| r.transcript.total_usage.total_tokens())
            .sum();
        let total_cost_usd: f64 = results.iter().map(|r| r.transcript.total_cost_usd).sum();

        // Group by (task_id, variant_id)
        let mut by_task_variant: BTreeMap<(String, String), Vec<&TrialExecutionResult>> =
            BTreeMap::new();
        let mut by_variant: BTreeMap<String, Vec<&TrialExecutionResult>> = BTreeMap::new();

        for r in results {
            by_task_variant
                .entry((r.spec.task_id.clone(), r.spec.variant_id.clone()))
                .or_default()
                .push(r);
            by_variant
                .entry(r.spec.variant_id.clone())
                .or_default()
                .push(r);
        }

        let mut per_task_metrics = Vec::with_capacity(by_task_variant.len());
        let mut task_metrics_by_variant: BTreeMap<String, Vec<TaskReliabilityMetrics>> =
            BTreeMap::new();

        for ((task_id, variant_id), group) in by_task_variant {
            let n = group.len();
            let c = group.iter().filter(|r| r.summary.passed).count();
            let mean_score = group.iter().map(|r| r.summary.score).sum::<f64>() / n.max(1) as f64;
            let pass_at_1 = estimate_pass_at_k(n, c, 1).unwrap_or(0.0);

            let mut pass_at_k = BTreeMap::new();
            let mut unbiased_pass_all_k = BTreeMap::new();
            for k in K_BUCKETS {
                if k <= n {
                    if let Ok(v) = estimate_pass_at_k(n, c, k) {
                        pass_at_k.insert(k, v);
                    }
                    if let Ok(v) = estimate_unbiased_all_pass_k(n, c, k) {
                        unbiased_pass_all_k.insert(k, v);
                    }
                }
            }

            let mut pass_power_k = BTreeMap::new();
            for k in POWER_BUCKETS {
                if let Ok(v) = estimate_pass_power_k(n, c, k) {
                    pass_power_k.insert(k, v);
                }
            }

            let latencies: Vec<f64> = group
                .iter()
                .map(|r| r.transcript.total_wall_latency_ms)
                .collect();
            let avg_tool_calls = group
                .iter()
                .map(|r| r.transcript.world_diff.total_tool_calls as f64)
                .sum::<f64>()
                / n.max(1) as f64;
            let avg_tokens = group
                .iter()
                .map(|r| r.transcript.total_usage.total_tokens() as f64)
                .sum::<f64>()
                / n.max(1) as f64;
            let cost_sum = group.iter().map(|r| r.transcript.total_cost_usd).sum();

            let metric = TaskReliabilityMetrics {
                task_id,
                variant_id: variant_id.clone(),
                total_trials: n,
                passed_trials: c,
                mean_score,
                pass_at_1,
                pass_at_k,
                pass_power_k,
                unbiased_pass_all_k,
                wilson_95_ci: wilson_confidence_interval(c, n, Z_95),
                flakiness_entropy: outcome_flakiness_entropy(c, n),
                avg_tool_calls,
                avg_tokens,
                total_cost_usd: cost_sum,
                latency_ms: DistributionSummary::from_samples(&latencies),
            };
            task_metrics_by_variant
                .entry(variant_id)
                .or_default()
                .push(metric.clone());
            per_task_metrics.push(metric);
        }

        let mut per_variant_summaries = Vec::with_capacity(by_variant.len());
        for (variant_id, v_trials) in by_variant {
            let task_list = task_metrics_by_variant
                .get(&variant_id)
                .cloned()
                .unwrap_or_default();
            let task_count = task_list.len().max(1);
            let v_total = v_trials.len();
            let v_passed = v_trials.iter().filter(|r| r.summary.passed).count();

            let macro_pass_at_1 =
                task_list.iter().map(|t| t.pass_at_1).sum::<f64>() / task_count as f64;

            let mut macro_pass_at_k = BTreeMap::new();
            for k in K_BUCKETS {
                let vals: Vec<f64> = task_list
                    .iter()
                    .filter_map(|t| t.pass_at_k.get(&k).copied())
                    .collect();
                if !vals.is_empty() {
                    macro_pass_at_k.insert(k, vals.iter().sum::<f64>() / vals.len() as f64);
                }
            }

            let mut macro_pass_power_k = BTreeMap::new();
            for k in POWER_BUCKETS {
                let vals: Vec<f64> = task_list
                    .iter()
                    .filter_map(|t| t.pass_power_k.get(&k).copied())
                    .collect();
                if !vals.is_empty() {
                    macro_pass_power_k.insert(k, vals.iter().sum::<f64>() / vals.len() as f64);
                }
            }

            let mean_flakiness = task_list.iter().map(|t| t.flakiness_entropy).sum::<f64>()
                / task_count as f64;

            let v_latencies: Vec<f64> = v_trials
                .iter()
                .map(|r| r.transcript.total_wall_latency_ms)
                .collect();
            let v_tokens: u64 = v_trials
                .iter()
                .map(|r| r.transcript.total_usage.total_tokens())
                .sum();
            let v_cost: f64 = v_trials.iter().map(|r| r.transcript.total_cost_usd).sum();

            let mut status_counts = BTreeMap::new();
            for r in &v_trials {
                let key = status_label(r.summary.status);
                *status_counts.entry(key.to_owned()).or_insert(0) += 1;
            }

            per_variant_summaries.push(VariantReliabilitySummary {
                variant_id,
                task_count: task_list.len(),
                total_trials: v_total,
                passed_trials: v_passed,
                macro_pass_at_1,
                macro_pass_at_k,
                macro_pass_power_k,
                micro_wilson_95_ci: wilson_confidence_interval(v_passed, v_total, Z_95),
                mean_flakiness_entropy: mean_flakiness,
                total_tokens: v_tokens,
                total_cost_usd: v_cost,
                latency_ms: DistributionSummary::from_samples(&v_latencies),
                status_counts,
            });
        }

        Self {
            suite_id: suite_id.to_owned(),
            total_trials,
            passed_trials,
            overall_pass_rate,
            overall_wilson_95_ci,
            total_tokens,
            total_cost_usd,
            latency_ms: DistributionSummary::from_samples(&all_latencies),
            per_task_metrics,
            per_variant_summaries,
        }
    }

    pub fn render_markdown_summary(&self) -> String {
        let mut md = String::new();
        md.push_str(&format!("# Benchmark Suite Report: `{}`\n\n", self.suite_id));
        md.push_str(&format!(
            "- **Overall Pass Rate**: `{:.2}%` ({}/{}) — 95% Wilson CI `[{:.2}%, {:.2}%]`\n",
            self.overall_pass_rate * 100.0,
            self.passed_trials,
            self.total_trials,
            self.overall_wilson_95_ci.0 * 100.0,
            self.overall_wilson_95_ci.1 * 100.0,
        ));
        md.push_str(&format!(
            "- **Total Tokens**: `{}` | **Estimated Cost**: `${:.4}` | **Latency p50/p95**: `{:.1}ms / {:.1}ms`\n\n",
            self.total_tokens, self.total_cost_usd, self.latency_ms.p50, self.latency_ms.p95
        ));

        md.push_str("## Variant Reliability (`pass@k` & `pass^k`)\n\n");
        md.push_str("| Variant | Trials | pass@1 | pass@3 | pass^3 (tau) | Flakiness H | Cost ($) | p95 (ms) |\n");
        md.push_str("|---|---:|---:|---:|---:|---:|---:|---:|\n");
        for v in &self.per_variant_summaries {
            let p_at_3 = v
                .macro_pass_at_k
                .get(&3)
                .map(|x| format!("{:.1}%", x * 100.0))
                .unwrap_or_else(|| "n/a".to_string());
            let p_hat_3 = v
                .macro_pass_power_k
                .get(&3)
                .map(|x| format!("{:.1}%", x * 100.0))
                .unwrap_or_else(|| "n/a".to_string());
            md.push_str(&format!(
                "| `{}` | {}/{} | {:.1}% | {} | {} | {:.3} | {:.4} | {:.1} |\n",
                v.variant_id,
                v.passed_trials,
                v.total_trials,
                v.macro_pass_at_1 * 100.0,
                p_at_3,
                p_hat_3,
                v.mean_flakiness_entropy,
                v.total_cost_usd,
                v.latency_ms.p95,
            ));
        }
        md
    }
}

fn status_label(status: TrialOutcomeStatus) -> &'static str {
    match status {
        TrialOutcomeStatus::Passed => "passed",
        TrialOutcomeStatus::FailedExpectations => "failed_expectations",
        TrialOutcomeStatus::TimedOut => "timed_out",
        TrialOutcomeStatus::BudgetExceeded => "budget_exceeded",
        TrialOutcomeStatus::AgentError => "agent_error",
        TrialOutcomeStatus::Cancelled => "cancelled",
    }
}
