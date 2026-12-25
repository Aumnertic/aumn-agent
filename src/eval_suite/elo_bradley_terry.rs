use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::eval_suite::DeterministicRng;
use crate::eval_suite::error::{EvalResult, EvalSuiteError};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchOutcome {
    WinA,
    WinB,
    Tie,
}

impl MatchOutcome {
    pub fn score_for_a(self) -> f64 {
        match self {
            Self::WinA => 1.0,
            Self::WinB => 0.0,
            Self::Tie => 0.5,
        }
    }

    pub fn flipped(self) -> Self {
        match self {
            Self::WinA => Self::WinB,
            Self::WinB => Self::WinA,
            Self::Tie => Self::Tie,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairwiseMatch {
    pub task_id: String,
    pub competitor_a: String,
    pub competitor_b: String,
    pub outcome: MatchOutcome,
    /// Optional flag indicating whether `(A, B)` was presented in swapped `(B, A)` prompt order.
    #[serde(default)]
    pub swapped_presentation: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LeaderboardEntry {
    pub rank: usize,
    pub competitor: String,
    pub bt_rating: f64,
    pub elo_rating: f64,
    pub ci_95_low: f64,
    pub ci_95_high: f64,
    pub matches_played: usize,
    pub wins: usize,
    pub losses: usize,
    pub ties: usize,
    pub empirical_win_rate: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PositionBiasReport {
    pub paired_swaps_evaluated: usize,
    pub consistent_pairs: usize,
    pub first_position_win_bias: f64,
    pub swap_consistency_rate: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecommendedMatchup {
    pub competitor_a: String,
    pub competitor_b: String,
    pub predicted_win_prob_a: f64,
    pub expected_information_gain: f64,
    pub prior_encounters: usize,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArenaConfig {
    pub base_rating: f64,
    pub scale: f64,
    pub elo_k_factor: f64,
    pub prior_pseudo_wins: f64,
    pub max_mm_iterations: usize,
    pub mm_tolerance: f64,
    pub bootstrap_resamples: usize,
    pub bootstrap_seed: u64,
}

impl Default for ArenaConfig {
    fn default() -> Self {
        Self {
            base_rating: 1500.0,
            scale: 400.0,
            elo_k_factor: 32.0,
            prior_pseudo_wins: 0.25,
            max_mm_iterations: 300,
            mm_tolerance: 1e-8,
            bootstrap_resamples: 200,
            bootstrap_seed: 0xB7AD_1E77_2026_0003,
        }
    }
}

/// Pairwise Arena Leaderboard Solver computing both online Elo and MLE Bradley-Terry ratings with bootstrap CIs.
#[derive(Debug, Clone, Default)]
pub struct PairwiseArena {
    pub config: ArenaConfig,
    matches: Vec<PairwiseMatch>,
}

impl PairwiseArena {
    pub fn new(config: ArenaConfig) -> Self {
        Self {
            config,
            matches: Vec::new(),
        }
    }

    pub fn record_match(&mut self, m: PairwiseMatch) {
        self.matches.push(m);
    }

    pub fn record_matches(&mut self, iter: impl IntoIterator<Item = PairwiseMatch>) {
        self.matches.extend(iter);
    }

    pub fn matches(&self) -> &[PairwiseMatch] {
        &self.matches
    }

    pub fn compute_leaderboard(&self) -> EvalResult<Vec<LeaderboardEntry>> {
        let competitors = collect_competitors(&self.matches);
        if competitors.is_empty() {
            return Err(EvalSuiteError::Statistics {
                reason: "cannot compute leaderboard from zero pairwise matches".to_string(),
            });
        }

        let idx_map: BTreeMap<&str, usize> = competitors
            .iter()
            .enumerate()
            .map(|(i, c)| (c.as_str(), i))
            .collect();
        let m = competitors.len();

        let bt_ratings = solve_bradley_terry_mm(&self.matches, &idx_map, m, &self.config);
        let elo_ratings = compute_incremental_elo(&self.matches, &idx_map, m, &self.config);

        // Non-parametric bootstrap over matches for 95% rating confidence intervals.
        let mut boot_samples: Vec<Vec<f64>> = vec![Vec::with_capacity(self.config.bootstrap_resamples); m];
        if self.config.bootstrap_resamples > 0 && !self.matches.is_empty() {
            let mut rng = DeterministicRng::new(self.config.bootstrap_seed);
            let mut resampled = Vec::with_capacity(self.matches.len());
            for _ in 0..self.config.bootstrap_resamples {
                resampled.clear();
                for _ in 0..self.matches.len() {
                    let pick = rng.next_usize(self.matches.len());
                    resampled.push(self.matches[pick].clone());
                }
                let r = solve_bradley_terry_mm(&resampled, &idx_map, m, &self.config);
                for (c_idx, &val) in r.iter().enumerate() {
                    boot_samples[c_idx].push(val);
                }
            }
        }

        let mut wins = vec![0usize; m];
        let mut losses = vec![0usize; m];
        let mut ties = vec![0usize; m];
        for item in &self.matches {
            let a = idx_map[item.competitor_a.as_str()];
            let b = idx_map[item.competitor_b.as_str()];
            match item.outcome {
                MatchOutcome::WinA => {
                    wins[a] += 1;
                    losses[b] += 1;
                }
                MatchOutcome::WinB => {
                    wins[b] += 1;
                    losses[a] += 1;
                }
                MatchOutcome::Tie => {
                    ties[a] += 1;
                    ties[b] += 1;
                }
            }
        }

        let mut entries = Vec::with_capacity(m);
        for (i, comp) in competitors.into_iter().enumerate() {
            let played = wins[i] + losses[i] + ties[i];
            let emp_rate = if played == 0 {
                0.5
            } else {
                (wins[i] as f64 + 0.5 * ties[i] as f64) / played as f64
            };
            let (ci_low, ci_high) = if boot_samples[i].is_empty() {
                (bt_ratings[i], bt_ratings[i])
            } else {
                boot_samples[i].sort_by(|a, b| a.total_cmp(b));
                let s = &boot_samples[i];
                let lo_idx = ((s.len() - 1) as f64 * 0.025).round() as usize;
                let hi_idx = ((s.len() - 1) as f64 * 0.975).round() as usize;
                (s[lo_idx], s[hi_idx])
            };

            entries.push(LeaderboardEntry {
                rank: 0,
                competitor: comp,
                bt_rating: bt_ratings[i],
                elo_rating: elo_ratings[i],
                ci_95_low: ci_low,
                ci_95_high: ci_high,
                matches_played: played,
                wins: wins[i],
                losses: losses[i],
                ties: ties[i],
                empirical_win_rate: emp_rate,
            });
        }

        entries.sort_by(|a, b| {
            b.bt_rating
                .total_cmp(&a.bt_rating)
                .then_with(|| a.competitor.cmp(&b.competitor))
        });
        for (idx, entry) in entries.iter_mut().enumerate() {
            entry.rank = idx + 1;
        }
        Ok(entries)
    }

    /// Predicts `P(A beats B)` from two Bradley-Terry or Elo ratings.
    pub fn predict_win_probability(&self, rating_a: f64, rating_b: f64) -> f64 {
        let exponent = (rating_b - rating_a) / self.config.scale;
        1.0 / (1.0 + 10.0_f64.powf(exponent))
    }

    /// Diagnoses judge position bias across tasks where both normal and `swapped_presentation` judgments exist.
    pub fn analyze_position_bias(&self) -> PositionBiasReport {
        let mut by_key: BTreeMap<(String, String, String), (Option<MatchOutcome>, Option<MatchOutcome>)> =
            BTreeMap::new();

        for m in &self.matches {
            let (c1, c2, norm_outcome) = if m.competitor_a <= m.competitor_b {
                (m.competitor_a.clone(), m.competitor_b.clone(), m.outcome)
            } else {
                (
                    m.competitor_b.clone(),
                    m.competitor_a.clone(),
                    m.outcome.flipped(),
                )
            };
            let slot = by_key.entry((m.task_id.clone(), c1, c2)).or_default();
            if m.swapped_presentation {
                slot.1 = Some(norm_outcome);
            } else {
                slot.0 = Some(norm_outcome);
            }
        }

        let mut paired = 0usize;
        let mut consistent = 0usize;
        let mut first_slot_wins = 0.0;
        let mut total_obs = 0usize;

        for m in &self.matches {
            total_obs += 1;
            // When `swapped_presentation == false`, `competitor_a` was shown in Slot 1;
            // when `true`, `competitor_b` was shown in Slot 1.
            let slot1_score = if !m.swapped_presentation {
                m.outcome.score_for_a()
            } else {
                1.0 - m.outcome.score_for_a()
            };
            first_slot_wins += slot1_score;
        }

        for (_, (forward, swapped)) in by_key {
            if let (Some(f), Some(s)) = (forward, swapped) {
                paired += 1;
                if f == s {
                    consistent += 1;
                }
            }
        }

        PositionBiasReport {
            paired_swaps_evaluated: paired,
            consistent_pairs: consistent,
            first_position_win_bias: if total_obs == 0 {
                0.0
            } else {
                (first_slot_wins / total_obs as f64) - 0.5
            },
            swap_consistency_rate: if paired == 0 {
                1.0
            } else {
                consistent as f64 / paired as f64
            },
        }
    }

    /// Recommends up to `top_k` high-information next matchups balancing close ratings (`p*(1-p)`) and sparse pair counts.
    pub fn recommend_next_matchups(&self, top_k: usize) -> EvalResult<Vec<RecommendedMatchup>> {
        let board = self.compute_leaderboard()?;
        let mut pair_counts: BTreeMap<(String, String), usize> = BTreeMap::new();
        for m in &self.matches {
            let key = if m.competitor_a <= m.competitor_b {
                (m.competitor_a.clone(), m.competitor_b.clone())
            } else {
                (m.competitor_b.clone(), m.competitor_a.clone())
            };
            *pair_counts.entry(key).or_insert(0) += 1;
        }

        let mut recs = Vec::new();
        for i in 0..board.len() {
            for j in (i + 1)..board.len() {
                let a = &board[i];
                let b = &board[j];
                let p = self.predict_win_probability(a.bt_rating, b.bt_rating);
                let key = if a.competitor <= b.competitor {
                    (a.competitor.clone(), b.competitor.clone())
                } else {
                    (b.competitor.clone(), a.competitor.clone())
                };
                let played = pair_counts.get(&key).copied().unwrap_or(0);
                // Fisher information of Bernoulli(p) scaled by exploration bonus 1 / sqrt(1 + played).
                let info = (4.0 * p * (1.0 - p)) / ((1.0 + played as f64).sqrt());
                recs.push(RecommendedMatchup {
                    competitor_a: a.competitor.clone(),
                    competitor_b: b.competitor.clone(),
                    predicted_win_prob_a: p,
                    expected_information_gain: info,
                    prior_encounters: played,
                });
            }
        }
        recs.sort_by(|x, y| {
            y.expected_information_gain
                .total_cmp(&x.expected_information_gain)
        });
        if recs.len() > top_k {
            recs.truncate(top_k);
        }
        Ok(recs)
    }
}

fn collect_competitors(matches: &[PairwiseMatch]) -> Vec<String> {
    let mut set = BTreeSet::new();
    for m in matches {
        set.insert(m.competitor_a.clone());
        set.insert(m.competitor_b.clone());
    }
    set.into_iter().collect()
}

fn compute_incremental_elo(
    matches: &[PairwiseMatch],
    idx_map: &BTreeMap<&str, usize>,
    m: usize,
    cfg: &ArenaConfig,
) -> Vec<f64> {
    let mut ratings = vec![cfg.base_rating; m];
    for item in matches {
        let a = idx_map[item.competitor_a.as_str()];
        let b = idx_map[item.competitor_b.as_str()];
        let expected_a = 1.0 / (1.0 + 10.0_f64.powf((ratings[b] - ratings[a]) / cfg.scale));
        let score_a = item.outcome.score_for_a();
        let delta = cfg.elo_k_factor * (score_a - expected_a);
        ratings[a] += delta;
        ratings[b] -= delta;
    }
    ratings
}

/// Minorization-Maximization (MM) solver for regularized Bradley-Terry maximum likelihood strengths.
fn solve_bradley_terry_mm(
    matches: &[PairwiseMatch],
    idx_map: &BTreeMap<&str, usize>,
    m: usize,
    cfg: &ArenaConfig,
) -> Vec<f64> {
    if m == 0 {
        return Vec::new();
    }
    if m == 1 {
        return vec![cfg.base_rating];
    }

    let mut wins_w = vec![0.0_f64; m];
    let mut games_n = vec![vec![0.0_f64; m]; m];

    // Weak symmetric Dirichlet/anchor pseudo-comparisons against every peer prevent divergence on 100% win rates.
    let prior = cfg.prior_pseudo_wins.max(1e-4) / (m - 1) as f64;
    for i in 0..m {
        for j in 0..m {
            if i != j {
                wins_w[i] += prior;
                games_n[i][j] += 2.0 * prior;
            }
        }
    }

    for item in matches {
        let a = idx_map[item.competitor_a.as_str()];
        let b = idx_map[item.competitor_b.as_str()];
        if a == b {
            continue;
        }
        let s_a = item.outcome.score_for_a();
        wins_w[a] += s_a;
        wins_w[b] += 1.0 - s_a;
        games_n[a][b] += 1.0;
        games_n[b][a] += 1.0;
    }

    let mut pi = vec![1.0_f64; m];
    let mut next_pi = vec![1.0_f64; m];

    for _ in 0..cfg.max_mm_iterations {
        for i in 0..m {
            let mut denom = 0.0;
            for j in 0..m {
                if i != j && games_n[i][j] > 0.0 {
                    denom += games_n[i][j] / (pi[i] + pi[j]);
                }
            }
            next_pi[i] = if denom > 0.0 {
                (wins_w[i] / denom).max(1e-12)
            } else {
                pi[i]
            };
        }

        // Normalize geometric mean of `pi` to 1.0 so log10(pi) centers cleanly at `cfg.base_rating`.
        let mean_ln = next_pi.iter().map(|v| v.ln()).sum::<f64>() / m as f64;
        let scale_factor = (-mean_ln).exp();
        let mut max_diff = 0.0_f64;
        for i in 0..m {
            next_pi[i] *= scale_factor;
            max_diff = max_diff.max((next_pi[i] - pi[i]).abs());
        }
        pi.copy_from_slice(&next_pi);
        if max_diff < cfg.mm_tolerance {
            break;
        }
    }

    pi.into_iter()
        .map(|strength| cfg.base_rating + cfg.scale * strength.log10())
        .collect()
}
