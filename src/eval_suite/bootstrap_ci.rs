use serde::{Deserialize, Serialize};

use crate::eval_suite::DeterministicRng;
use crate::eval_suite::error::{EvalResult, EvalSuiteError};
use crate::eval_suite::hypothesis::erfc_approx;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BootstrapInterval {
    pub point_estimate: f64,
    pub confidence_level: f64,
    pub percentile_low: f64,
    pub percentile_high: f64,
    pub bca_low: f64,
    pub bca_high: f64,
    pub bias_z0: f64,
    pub acceleration_a: f64,
    pub bootstrap_se: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PermutationTestResult {
    pub observed_mean_diff: f64,
    pub two_sided_p_value: f64,
    pub one_sided_b_greater_p_value: f64,
    pub permutations_evaluated: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultipleTestingMethod {
    HolmBonferroni,
    BenjaminiHochbergFdr,
}

/// Computes Percentile and BCa (Bias-Corrected and Accelerated) bootstrap confidence intervals
/// for the paired mean difference `mean(B - A)`.
pub fn paired_bca_bootstrap_ci(
    paired_a: &[f64],
    paired_b: &[f64],
    confidence_level: f64,
    resamples: usize,
    seed: u64,
) -> EvalResult<BootstrapInterval> {
    if paired_a.len() != paired_b.len() || paired_a.len() < 2 {
        return Err(EvalSuiteError::Statistics {
            reason: "paired_bca_bootstrap_ci requires equal-length slices with >= 2 pairs"
                .to_string(),
        });
    }
    if !(0.5..1.0).contains(&confidence_level) {
        return Err(EvalSuiteError::Statistics {
            reason: format!("confidence_level must lie in [0.5, 1.0), got {confidence_level}"),
        });
    }

    let diffs: Vec<f64> = paired_a
        .iter()
        .zip(paired_b.iter())
        .map(|(&a, &b)| b - a)
        .collect();
    bca_bootstrap_single_series(&diffs, confidence_level, resamples, seed)
}

/// Computes Percentile and BCa bootstrap confidence intervals for two independent (unpaired) samples `mean(B) - mean(A)`.
pub fn two_sample_bootstrap_difference_ci(
    sample_a: &[f64],
    sample_b: &[f64],
    confidence_level: f64,
    resamples: usize,
    seed: u64,
) -> EvalResult<BootstrapInterval> {
    if sample_a.len() < 2 || sample_b.len() < 2 {
        return Err(EvalSuiteError::Statistics {
            reason: "two_sample_bootstrap_difference_ci requires >= 2 samples per arm".to_string(),
        });
    }

    let na = sample_a.len();
    let nb = sample_b.len();
    let sum_a: f64 = sample_a.iter().sum();
    let sum_b: f64 = sample_b.iter().sum();
    let theta_hat = (sum_b / nb as f64) - (sum_a / na as f64);

    let b_iters = resamples.max(200);
    let mut rng = DeterministicRng::new(seed);
    let mut boot = Vec::with_capacity(b_iters);
    let mut count_less = 0usize;

    for _ in 0..b_iters {
        let mut sa = 0.0;
        for _ in 0..na {
            sa += sample_a[rng.next_usize(na)];
        }
        let mut sb = 0.0;
        for _ in 0..nb {
            sb += sample_b[rng.next_usize(nb)];
        }
        let stat = (sb / nb as f64) - (sa / na as f64);
        if stat < theta_hat {
            count_less += 1;
        }
        boot.push(stat);
    }
    boot.sort_by(|x, y| x.total_cmp(y));

    // Two-sample delete-1 jackknife acceleration across both arms combined.
    let mut jack = Vec::with_capacity(na + nb);
    for i in 0..na {
        let ja = (sum_a - sample_a[i]) / (na - 1) as f64;
        jack.push((sum_b / nb as f64) - ja);
    }
    for j in 0..nb {
        let jb = (sum_b - sample_b[j]) / (nb - 1) as f64;
        jack.push(jb - (sum_a / na as f64));
    }

    finalize_bca_interval(theta_hat, &boot, count_less, &jack, confidence_level)
}

fn bca_bootstrap_single_series(
    values: &[f64],
    confidence_level: f64,
    resamples: usize,
    seed: u64,
) -> EvalResult<BootstrapInterval> {
    let n = values.len();
    let total_sum: f64 = values.iter().sum();
    let theta_hat = total_sum / n as f64;

    let b_iters = resamples.max(200);
    let mut rng = DeterministicRng::new(seed);
    let mut boot = Vec::with_capacity(b_iters);
    let mut count_less = 0usize;

    for _ in 0..b_iters {
        let mut s = 0.0;
        for _ in 0..n {
            s += values[rng.next_usize(n)];
        }
        let stat = s / n as f64;
        if stat < theta_hat {
            count_less += 1;
        }
        boot.push(stat);
    }
    boot.sort_by(|x, y| x.total_cmp(y));

    let jack: Vec<f64> = values
        .iter()
        .map(|&v| (total_sum - v) / (n - 1) as f64)
        .collect();

    finalize_bca_interval(theta_hat, &boot, count_less, &jack, confidence_level)
}

fn finalize_bca_interval(
    theta_hat: f64,
    sorted_boot: &[f64],
    count_less: usize,
    jackknife_estimates: &[f64],
    confidence_level: f64,
) -> EvalResult<BootstrapInterval> {
    let b = sorted_boot.len();
    let alpha = 1.0 - confidence_level;
    let p_lo = 0.5 * alpha;
    let p_hi = 1.0 - 0.5 * alpha;

    let pct_low = sorted_quantile(sorted_boot, p_lo);
    let pct_high = sorted_quantile(sorted_boot, p_hi);

    let boot_mean = sorted_boot.iter().sum::<f64>() / b as f64;
    let boot_var = sorted_boot
        .iter()
        .map(|x| (x - boot_mean).powi(2))
        .sum::<f64>()
        / (b.saturating_sub(1).max(1)) as f64;

    // Degenerate zero-variance series: return point estimate cleanly.
    if (sorted_boot[b - 1] - sorted_boot[0]).abs() <= 1e-15 {
        return Ok(BootstrapInterval {
            point_estimate: theta_hat,
            confidence_level,
            percentile_low: theta_hat,
            percentile_high: theta_hat,
            bca_low: theta_hat,
            bca_high: theta_hat,
            bias_z0: 0.0,
            acceleration_a: 0.0,
            bootstrap_se: 0.0,
        });
    }

    let prop_less = (count_less as f64 / b as f64).clamp(1.0 / (2.0 * b as f64), 1.0 - 1.0 / (2.0 * b as f64));
    let z0 = standard_normal_inv_cdf(prop_less);

    let j_mean = jackknife_estimates.iter().sum::<f64>() / jackknife_estimates.len() as f64;
    let mut num_a = 0.0;
    let mut den_a = 0.0;
    for &th_i in jackknife_estimates {
        let d = j_mean - th_i;
        num_a += d.powi(3);
        den_a += d.powi(2);
    }
    let accel = if den_a <= 1e-18 {
        0.0
    } else {
        num_a / (6.0 * den_a.powf(1.5))
    };

    let adjust_quantile = |q: f64| -> f64 {
        let z_q = standard_normal_inv_cdf(q);
        let numer = z0 + z_q;
        let denom = 1.0 - accel * numer;
        if denom.abs() <= 1e-9 {
            q
        } else {
            standard_normal_cdf(z0 + numer / denom).clamp(0.0, 1.0)
        }
    };

    let adj_lo = adjust_quantile(p_lo);
    let adj_hi = adjust_quantile(p_hi);

    Ok(BootstrapInterval {
        point_estimate: theta_hat,
        confidence_level,
        percentile_low: pct_low,
        percentile_high: pct_high,
        bca_low: sorted_quantile(sorted_boot, adj_lo),
        bca_high: sorted_quantile(sorted_boot, adj_hi),
        bias_z0: z0,
        acceleration_a: accel,
        bootstrap_se: boot_var.sqrt(),
    })
}

fn sorted_quantile(sorted: &[f64], q: f64) -> f64 {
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

/// Exact (for `n <= 14`) or Monte-Carlo sign-flip permutation test on paired task differences `B_i - A_i`.
pub fn paired_permutation_test(
    paired_a: &[f64],
    paired_b: &[f64],
    max_permutations: usize,
    seed: u64,
) -> EvalResult<PermutationTestResult> {
    if paired_a.len() != paired_b.len() || paired_a.is_empty() {
        return Err(EvalSuiteError::Statistics {
            reason: "paired_permutation_test requires equal-length non-empty slices".to_string(),
        });
    }

    let diffs: Vec<f64> = paired_a
        .iter()
        .zip(paired_b.iter())
        .map(|(&a, &b)| b - a)
        .collect();
    let n = diffs.len();
    let obs = diffs.iter().sum::<f64>() / n as f64;

    if n <= 14 && (1usize << n) <= max_permutations.max(16_384) {
        let total = 1usize << n;
        let mut two_sided_extreme = 0usize;
        let mut one_sided_extreme = 0usize;
        for mask in 0..total {
            let mut s = 0.0;
            for (bit, &d) in diffs.iter().enumerate() {
                if ((mask >> bit) & 1) == 1 {
                    s -= d;
                } else {
                    s += d;
                }
            }
            let mean = s / n as f64;
            if mean.abs() + 1e-12 >= obs.abs() {
                two_sided_extreme += 1;
            }
            if mean + 1e-12 >= obs {
                one_sided_extreme += 1;
            }
        }
        return Ok(PermutationTestResult {
            observed_mean_diff: obs,
            two_sided_p_value: two_sided_extreme as f64 / total as f64,
            one_sided_b_greater_p_value: one_sided_extreme as f64 / total as f64,
            permutations_evaluated: total,
        });
    }

    let iters = max_permutations.max(500);
    let mut rng = DeterministicRng::new(seed);
    let mut two_ext = 1usize;
    let mut one_ext = 1usize;
    for _ in 0..iters {
        let mut s = 0.0;
        for &d in &diffs {
            if (rng.next_u64() & 1) == 1 {
                s -= d;
            } else {
                s += d;
            }
        }
        let mean = s / n as f64;
        if mean.abs() + 1e-12 >= obs.abs() {
            two_ext += 1;
        }
        if mean + 1e-12 >= obs {
            one_ext += 1;
        }
    }

    Ok(PermutationTestResult {
        observed_mean_diff: obs,
        two_sided_p_value: (two_ext as f64 / (iters + 1) as f64).clamp(0.0, 1.0),
        one_sided_b_greater_p_value: (one_ext as f64 / (iters + 1) as f64).clamp(0.0, 1.0),
        permutations_evaluated: iters,
    })
}

/// Applies Holm-Bonferroni (FWER) or Benjamini-Hochberg (FDR) adjustment across a family of raw p-values.
pub fn adjust_p_values(raw_p_values: &[f64], method: MultipleTestingMethod) -> Vec<f64> {
    let m = raw_p_values.len();
    if m == 0 {
        return Vec::new();
    }
    let mut indexed: Vec<(usize, f64)> = raw_p_values
        .iter()
        .enumerate()
        .map(|(i, &p)| (i, p.clamp(0.0, 1.0)))
        .collect();
    indexed.sort_by(|a, b| a.1.total_cmp(&b.1));

    let mut adjusted_sorted = vec![0.0; m];
    match method {
        MultipleTestingMethod::HolmBonferroni => {
            let mut running_max: f64 = 0.0;
            for (rank_idx, &(_, p)) in indexed.iter().enumerate() {
                let factor = (m - rank_idx) as f64;
                running_max = running_max.max((p * factor).min(1.0));
                adjusted_sorted[rank_idx] = running_max;
            }
        }
        MultipleTestingMethod::BenjaminiHochbergFdr => {
            let mut running_min: f64 = 1.0;
            for rank_idx in (0..m).rev() {
                let p = indexed[rank_idx].1;
                let rank_1 = (rank_idx + 1) as f64;
                running_min = running_min.min(((p * m as f64) / rank_1).min(1.0));
                adjusted_sorted[rank_idx] = running_min;
            }
        }
    }

    let mut out = vec![0.0; m];
    for (rank_idx, &(orig_idx, _)) in indexed.iter().enumerate() {
        out[orig_idx] = adjusted_sorted[rank_idx];
    }
    out
}

/// Estimates per-arm sample size required to detect `min_detectable_diff` with two-sided `alpha` and `power`.
pub fn required_sample_size_per_arm(
    std_dev: f64,
    min_detectable_diff: f64,
    alpha: f64,
    power: f64,
    paired: bool,
) -> EvalResult<usize> {
    if std_dev <= 0.0 || min_detectable_diff <= 0.0 || !(0.001..0.5).contains(&alpha) || !(0.5..0.9999).contains(&power) {
        return Err(EvalSuiteError::Statistics {
            reason: "invalid power / sample-size parameters".to_string(),
        });
    }
    let z_alpha = standard_normal_inv_cdf(1.0 - 0.5 * alpha);
    let z_beta = standard_normal_inv_cdf(power);
    let variance_factor = if paired { 1.0 } else { 2.0 };
    let n = variance_factor * ((z_alpha + z_beta) * std_dev / min_detectable_diff).powi(2);
    Ok((n.ceil() as usize).max(2))
}

pub fn standard_normal_cdf(z: f64) -> f64 {
    0.5 * erfc_approx(-z / std::f64::consts::SQRT_2)
}

/// Acklam's rational approximation to `Phi^{-1}(p)` for `p in (0, 1)`, accurate to `< 1.15e-9`.
pub fn standard_normal_inv_cdf(p: f64) -> f64 {
    const A: [f64; 6] = [
        -3.969_683_028_665_376e1,
        2.209_460_984_245_205e2,
        -2.759_285_104_469_687e2,
        1.383_577_518_672_69e2,
        -3.066_479_806_614_716e1,
        2.506_628_277_459_239,
    ];
    const B: [f64; 5] = [
        -5.447_609_879_822_406e1,
        1.615_858_368_580_409e2,
        -1.556_989_798_598_866e2,
        6.680_131_188_771_972e1,
        -1.328_068_155_288_572e1,
    ];
    const C: [f64; 6] = [
        -7.784_894_002_430_293e-3,
        -3.223_964_580_411_365e-1,
        -2.400_758_277_161_838,
        -2.549_732_539_343_734,
        4.374_664_141_464_968,
        2.938_163_982_698_783,
    ];
    const D: [f64; 4] = [
        7.784_695_709_041_462e-3,
        3.224_671_290_700_398e-1,
        2.445_134_137_142_996,
        3.754_408_661_907_416,
    ];

    let clamped = p.clamp(1e-15, 1.0 - 1e-15);
    let p_low = 0.02425;
    let p_high = 1.0 - p_low;

    if clamped < p_low {
        let q = (-2.0 * clamped.ln()).sqrt();
        (((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    } else if clamped <= p_high {
        let q = clamped - 0.5;
        let r = q * q;
        (((((A[0] * r + A[1]) * r + A[2]) * r + A[3]) * r + A[4]) * r + A[5]) * q
            / (((((B[0] * r + B[1]) * r + B[2]) * r + B[3]) * r + B[4]) * r + 1.0)
    } else {
        let q = (-2.0 * (1.0 - clamped).ln()).sqrt();
        -(((((C[0] * q + C[1]) * q + C[2]) * q + C[3]) * q + C[4]) * q + C[5])
            / ((((D[0] * q + D[1]) * q + D[2]) * q + D[3]) * q + 1.0)
    }
}
