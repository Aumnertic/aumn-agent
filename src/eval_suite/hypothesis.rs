use serde::{Deserialize, Serialize};

use crate::eval_suite::error::{EvalResult, EvalSuiteError};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WelchTTestResult {
    pub mean_a: f64,
    pub mean_b: f64,
    pub mean_diff_b_minus_a: f64,
    pub t_statistic: f64,
    pub degrees_of_freedom: f64,
    pub two_sided_p_value: f64,
    pub one_sided_b_greater_p_value: f64,
    pub cohens_d: f64,
    pub hedges_g: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MannWhitneyResult {
    pub n_a: usize,
    pub n_b: usize,
    pub u_statistic_b: f64,
    pub z_statistic: f64,
    pub two_sided_p_value: f64,
    /// Non-parametric effect size `P(B > A) - P(A > B)` in `[-1.0, 1.0]`.
    pub cliffs_delta: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WilcoxonSignedRankResult {
    pub non_zero_pairs: usize,
    pub w_plus: f64,
    pub w_minus: f64,
    pub z_statistic: f64,
    pub two_sided_p_value: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct McNemarResult {
    pub discordant_a_only: usize,
    pub discordant_b_only: usize,
    pub chi_square_cc: f64,
    pub two_sided_p_value: f64,
    pub net_win_rate_delta: f64,
}

/// Welch's unequal-variance two-sample t-test comparing `sample_a` (baseline) vs `sample_b` (candidate).
pub fn welch_t_test(sample_a: &[f64], sample_b: &[f64]) -> EvalResult<WelchTTestResult> {
    if sample_a.len() < 2 || sample_b.len() < 2 {
        return Err(EvalSuiteError::Statistics {
            reason: format!(
                "Welch's t-test requires >= 2 observations per group, got ({}, {})",
                sample_a.len(),
                sample_b.len()
            ),
        });
    }

    let na = sample_a.len() as f64;
    let nb = sample_b.len() as f64;
    let mean_a = sample_a.iter().sum::<f64>() / na;
    let mean_b = sample_b.iter().sum::<f64>() / nb;

    let var_a = sample_a.iter().map(|x| (x - mean_a).powi(2)).sum::<f64>() / (na - 1.0);
    let var_b = sample_b.iter().map(|x| (x - mean_b).powi(2)).sum::<f64>() / (nb - 1.0);
    let diff = mean_b - mean_a;

    let se_a = var_a / na;
    let se_b = var_b / nb;
    let se_total = (se_a + se_b).sqrt();

    if se_total <= 1e-15 {
        let p = if diff.abs() <= 1e-15 { 1.0 } else { 0.0 };
        let one_p = if diff > 1e-15 {
            0.0
        } else if diff < -1e-15 {
            1.0
        } else {
            0.5
        };
        return Ok(WelchTTestResult {
            mean_a,
            mean_b,
            mean_diff_b_minus_a: diff,
            t_statistic: if diff.abs() <= 1e-15 {
                0.0
            } else {
                diff.signum() * 1e9
            },
            degrees_of_freedom: na + nb - 2.0,
            two_sided_p_value: p,
            one_sided_b_greater_p_value: one_p,
            cohens_d: 0.0,
            hedges_g: 0.0,
        });
    }

    let t_stat = diff / se_total;
    let df_num = (se_a + se_b).powi(2);
    let df_den = (se_a.powi(2) / (na - 1.0)) + (se_b.powi(2) / (nb - 1.0));
    let df = (df_num / df_den.max(1e-18)).max(1.0);

    // Exact two-sided p-value from Student's t distribution via regularized incomplete beta function:
    // P(|T| >= |t|) = I_{df / (df + t^2)}(df / 2, 1 / 2)
    let x = df / (df + t_stat * t_stat);
    let two_sided_p = regularized_incomplete_beta(x, 0.5 * df, 0.5).clamp(0.0, 1.0);
    let one_sided_p = if t_stat >= 0.0 {
        0.5 * two_sided_p
    } else {
        1.0 - 0.5 * two_sided_p
    };

    let pooled_sd = (((na - 1.0) * var_a + (nb - 1.0) * var_b) / (na + nb - 2.0))
        .max(1e-18)
        .sqrt();
    let cohens_d = diff / pooled_sd;
    let j_corr = 1.0 - (3.0 / (4.0 * (na + nb) - 9.0).max(4.0));
    let hedges_g = cohens_d * j_corr;

    Ok(WelchTTestResult {
        mean_a,
        mean_b,
        mean_diff_b_minus_a: diff,
        t_statistic: t_stat,
        degrees_of_freedom: df,
        two_sided_p_value: two_sided_p,
        one_sided_b_greater_p_value: one_sided_p,
        cohens_d,
        hedges_g,
    })
}

/// Non-parametric Mann-Whitney U (Wilcoxon rank-sum) test with tie correction and Cliff's delta.
pub fn mann_whitney_u_test(sample_a: &[f64], sample_b: &[f64]) -> EvalResult<MannWhitneyResult> {
    if sample_a.is_empty() || sample_b.is_empty() {
        return Err(EvalSuiteError::Statistics {
            reason: "Mann-Whitney U test requires non-empty groups".to_string(),
        });
    }

    let n_a = sample_a.len();
    let n_b = sample_b.len();
    let n_total = n_a + n_b;

    // Group tag: 0 = A, 1 = B
    let mut combined: Vec<(f64, u8)> = Vec::with_capacity(n_total);
    for &x in sample_a {
        combined.push((x, 0));
    }
    for &y in sample_b {
        combined.push((y, 1));
    }
    combined.sort_by(|a, b| a.0.total_cmp(&b.0));

    let mut rank_sum_b = 0.0;
    let mut tie_term = 0.0;
    let mut i = 0usize;
    while i < n_total {
        let mut j = i + 1;
        while j < n_total && (combined[j].0 - combined[i].0).abs() <= 1e-12 {
            j += 1;
        }
        // 1-indexed mid-rank across tied block `i..j`
        let mid_rank = 0.5 * ((i + 1 + j) as f64);
        let t = (j - i) as f64;
        if t > 1.0 {
            tie_term += t.powi(3) - t;
        }
        for item in &combined[i..j] {
            if item.1 == 1 {
                rank_sum_b += mid_rank;
            }
        }
        i = j;
    }

    let na_f = n_a as f64;
    let nb_f = n_b as f64;
    let n_f = n_total as f64;

    let u_b = rank_sum_b - 0.5 * nb_f * (nb_f + 1.0);
    let mean_u = 0.5 * na_f * nb_f;
    let tie_adj = if n_f > 1.0 {
        tie_term / (n_f * (n_f - 1.0))
    } else {
        0.0
    };
    let var_u = (na_f * nb_f / 12.0) * ((n_f + 1.0) - tie_adj).max(0.0);

    let (z_stat, p_val) = if var_u <= 1e-15 {
        (0.0, 1.0)
    } else {
        let diff = u_b - mean_u;
        let cc = (diff.abs() - 0.5).max(0.0) * diff.signum();
        let z = cc / var_u.sqrt();
        let p = erfc_approx(z.abs() / std::f64::consts::SQRT_2).clamp(0.0, 1.0);
        (z, p)
    };

    let cliffs_delta = ((2.0 * u_b) / (na_f * nb_f) - 1.0).clamp(-1.0, 1.0);

    Ok(MannWhitneyResult {
        n_a,
        n_b,
        u_statistic_b: u_b,
        z_statistic: z_stat,
        two_sided_p_value: p_val,
        cliffs_delta,
    })
}

/// Paired Wilcoxon signed-rank test on per-task differences `b_i - a_i`.
pub fn wilcoxon_signed_rank_test(
    paired_a: &[f64],
    paired_b: &[f64],
) -> EvalResult<WilcoxonSignedRankResult> {
    if paired_a.len() != paired_b.len() || paired_a.is_empty() {
        return Err(EvalSuiteError::Statistics {
            reason: "Wilcoxon signed-rank test requires equal-length non-empty paired slices"
                .to_string(),
        });
    }

    let mut diffs: Vec<(f64, i8)> = paired_a
        .iter()
        .zip(paired_b.iter())
        .map(|(&a, &b)| b - a)
        .filter(|d| d.abs() > 1e-12)
        .map(|d| (d.abs(), if d > 0.0 { 1 } else { -1 }))
        .collect();

    if diffs.is_empty() {
        return Ok(WilcoxonSignedRankResult {
            non_zero_pairs: 0,
            w_plus: 0.0,
            w_minus: 0.0,
            z_statistic: 0.0,
            two_sided_p_value: 1.0,
        });
    }

    diffs.sort_by(|x, y| x.0.total_cmp(&y.0));
    let n = diffs.len();
    let mut w_plus = 0.0;
    let mut w_minus = 0.0;
    let mut tie_term = 0.0;

    let mut i = 0usize;
    while i < n {
        let mut j = i + 1;
        while j < n && (diffs[j].0 - diffs[i].0).abs() <= 1e-12 {
            j += 1;
        }
        let mid_rank = 0.5 * ((i + 1 + j) as f64);
        let t = (j - i) as f64;
        if t > 1.0 {
            tie_term += t.powi(3) - t;
        }
        for &(_, sign) in &diffs[i..j] {
            if sign > 0 {
                w_plus += mid_rank;
            } else {
                w_minus += mid_rank;
            }
        }
        i = j;
    }

    let nf = n as f64;
    let mean_w = nf * (nf + 1.0) / 4.0;
    let var_w = (nf * (nf + 1.0) * (2.0 * nf + 1.0) / 24.0 - tie_term / 48.0).max(1e-12);
    let delta = w_plus - mean_w;
    let cc = (delta.abs() - 0.5).max(0.0) * delta.signum();
    let z = cc / var_w.sqrt();
    let p = erfc_approx(z.abs() / std::f64::consts::SQRT_2).clamp(0.0, 1.0);

    Ok(WilcoxonSignedRankResult {
        non_zero_pairs: n,
        w_plus,
        w_minus,
        z_statistic: z,
        two_sided_p_value: p,
    })
}

/// McNemar's test for paired pass/fail outcomes across identical tasks.
pub fn mcnemar_paired_test(pass_a: &[bool], pass_b: &[bool]) -> EvalResult<McNemarResult> {
    if pass_a.len() != pass_b.len() || pass_a.is_empty() {
        return Err(EvalSuiteError::Statistics {
            reason: "McNemar's test requires equal-length non-empty boolean slices".to_string(),
        });
    }

    let mut a_only = 0usize;
    let mut b_only = 0usize;
    for (&pa, &pb) in pass_a.iter().zip(pass_b.iter()) {
        match (pa, pb) {
            (true, false) => a_only += 1,
            (false, true) => b_only += 1,
            _ => {}
        }
    }

    let discordant = a_only + b_only;
    let net_delta = (b_only as f64 - a_only as f64) / pass_a.len() as f64;
    if discordant == 0 {
        return Ok(McNemarResult {
            discordant_a_only: 0,
            discordant_b_only: 0,
            chi_square_cc: 0.0,
            two_sided_p_value: 1.0,
            net_win_rate_delta: 0.0,
        });
    }

    let diff_cc = ((b_only as f64 - a_only as f64).abs() - 1.0).max(0.0);
    let chi2 = (diff_cc * diff_cc) / (discordant as f64);
    // For 1 degree of freedom, P(Chi^2_1 >= x) = erfc(sqrt(x / 2))
    let p = if discordant <= 25 {
        exact_binomial_two_sided_half(b_only.min(a_only), discordant)
    } else {
        erfc_approx((0.5 * chi2).sqrt()).clamp(0.0, 1.0)
    };

    Ok(McNemarResult {
        discordant_a_only: a_only,
        discordant_b_only: b_only,
        chi_square_cc: chi2,
        two_sided_p_value: p,
        net_win_rate_delta: net_delta,
    })
}

fn exact_binomial_two_sided_half(k_min: usize, n: usize) -> f64 {
    let mut tail = 0.0;
    let ln_half_n = -(n as f64) * std::f64::consts::LN_2;
    for j in 0..=k_min {
        let ln_comb =
            ln_gamma((n + 1) as f64) - ln_gamma((j + 1) as f64) - ln_gamma((n - j + 1) as f64);
        tail += (ln_comb + ln_half_n).exp();
    }
    (2.0 * tail).clamp(0.0, 1.0)
}

/// Complementary error function `erfc(x)` accurate to `< 1.2e-7` (Numerical Recipes Chebyshev fit).
pub(crate) fn erfc_approx(x: f64) -> f64 {
    let z = x.abs();
    let t = 1.0 / (1.0 + 0.5 * z);
    let ans = t
        * (-z * z - 1.265_512_23
            + t * (1.000_023_68
                + t * (0.374_091_96
                    + t * (0.096_784_18
                        + t * (-0.186_288_06
                            + t * (0.278_868_07
                                + t * (-1.135_203_98
                                    + t * (1.488_515_87
                                        + t * (-0.822_152_23 + t * 0.170_872_77)))))))))
            .exp();
    if x >= 0.0 { ans } else { 2.0 - ans }
}

/// Lanczos `ln(Gamma(z))` approximation (`g = 7`, 9 terms, ~15 digits precision for `z > 0`).
pub(crate) fn ln_gamma(z: f64) -> f64 {
    const COEFFS: [f64; 9] = [
        0.999_999_999_999_809_9,
        676.520_368_121_885_1,
        -1_259.139_216_722_402_8,
        771.323_428_777_653_1,
        -176.615_029_162_140_6,
        12.507_343_278_686_905,
        -0.138_571_095_265_720_12,
        9.984_369_578_019_572e-6,
        1.505_632_735_149_311_6e-7,
    ];
    let z_minus = z - 1.0;
    let mut x = COEFFS[0];
    for (i, &c) in COEFFS.iter().enumerate().skip(1) {
        x += c / (z_minus + i as f64);
    }
    let t = z_minus + 7.5;
    0.5 * (std::f64::consts::TAU).ln() + (z_minus + 0.5) * t.ln() - t + x.ln()
}

/// Regularized incomplete beta function `I_x(a, b)` via symmetry reduction and Lentz's continued fraction.
pub(crate) fn regularized_incomplete_beta(x: f64, a: f64, b: f64) -> f64 {
    if x <= 0.0 {
        return 0.0;
    }
    if x >= 1.0 {
        return 1.0;
    }
    let ln_beta = ln_gamma(a) + ln_gamma(b) - ln_gamma(a + b);
    let front = (a * x.ln() + b * (1.0 - x).ln() - ln_beta).exp();
    if x < (a + 1.0) / (a + b + 2.0) {
        front * betacf(x, a, b) / a
    } else {
        1.0 - front * betacf(1.0 - x, b, a) / b
    }
}

fn betacf(x: f64, a: f64, b: f64) -> f64 {
    const MAX_IT: usize = 200;
    const EPS: f64 = 3.0e-14;
    const FPMIN: f64 = 1.0e-30;

    let qab = a + b;
    let qap = a + 1.0;
    let qam = a - 1.0;
    let mut c = 1.0;
    let mut d = 1.0 - qab * x / qap;
    if d.abs() < FPMIN {
        d = FPMIN;
    }
    d = 1.0 / d;
    let mut h = d;

    for m in 1..=MAX_IT {
        let mf = m as f64;
        let m2 = 2.0 * mf;
        let aa_even = mf * (b - mf) * x / ((qam + m2) * (a + m2));
        d = 1.0 + aa_even * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = 1.0 + aa_even / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        h *= d * c;

        let aa_odd = -(a + mf) * (qab + mf) * x / ((a + m2) * (qap + m2));
        d = 1.0 + aa_odd * d;
        if d.abs() < FPMIN {
            d = FPMIN;
        }
        c = 1.0 + aa_odd / c;
        if c.abs() < FPMIN {
            c = FPMIN;
        }
        d = 1.0 / d;
        let del = d * c;
        h *= del;
        if (del - 1.0).abs() < EPS {
            break;
        }
    }
    h
}
