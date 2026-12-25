//! Social Choice & Multi-Agent Voting Mechanisms (`VotingEngine`) — Condorcet Pairwise Matrix +
//! Schulze Widest-Beatpath Cycle Resolution, Smith Set Extraction, Borda & Dowdall Harmonic Count,
//! Instant-Runoff Ranked-Choice Voting (IRV), Approval Voting, and Brier-Calibrated Log-Odds
//! Confidence-Weighted Plurality.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::topology::AgentId;

/// Ballot cast by an agent or judge ranking and/or approving candidate options.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedBallot {
    /// Voting agent ID.
    pub voter_id: AgentId,
    /// Strict preference ordering from most preferred (`index 0`) to least preferred.
    /// Any registered candidate omitted from `ranking` is treated as tied last below all ranked items.
    pub ranking: Vec<String>,
    /// Self-reported voter confidence in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Historical Brier calibration error in `[0.0, 1.0]` (`0.0` = perfectly calibrated oracle,
    /// `0.25` = uninformative coin-flip).
    pub brier_error: f64,
    /// Optional explicit set of approved candidates for [`VotingRule::Approval`].
    /// Defaults to the top candidate in `ranking` when empty.
    pub approved_candidates: BTreeSet<String>,
}

impl RankedBallot {
    /// Constructs a ranked ballot with default calibration (`brier_error = 0.08`).
    pub fn new<I, S>(voter_id: impl Into<String>, ranking: I, confidence: f64) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let rank_vec: Vec<String> = ranking.into_iter().map(Into::into).collect();
        let approved = rank_vec.first().cloned().into_iter().collect();
        Self {
            voter_id: voter_id.into(),
            ranking: rank_vec,
            confidence: confidence.clamp(0.01, 0.999),
            brier_error: 0.08,
            approved_candidates: approved,
        }
    }

    /// Overrides the voter's historical Brier calibration error `[0.0, 1.0]`.
    pub fn with_brier_error(mut self, brier_error: f64) -> Self {
        self.brier_error = brier_error.clamp(0.0, 1.0);
        self
    }

    /// Sets the explicit approval set for [`VotingRule::Approval`].
    pub fn with_approvals<I, S>(mut self, approvals: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.approved_candidates = approvals.into_iter().map(Into::into).collect();
        self
    }

    /// Effective epistemic log-odds weight calibrated by `brier_error`.
    pub fn calibrated_epistemic_weight(&self) -> f64 {
        // Clamp p into `[0.52, 0.995]` mapped smoothly from `[0.01, 0.999]` so positive confidence
        // maps to positive voting weight with steeper amplification near high certainty.
        let effective_p = (0.50 + 0.48 * self.confidence.clamp(0.01, 0.999)).clamp(0.505, 0.99);
        let log_odds = (effective_p / (1.0 - effective_p)).ln();
        let calibration_factor = (1.0 - self.brier_error.clamp(0.0, 0.95)).powi(2);
        (log_odds * calibration_factor).max(0.02)
    }
}

/// Social choice aggregation rule applied by [`VotingEngine`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VotingRule {
    /// Selects the pure Condorcet winner if one exists, otherwise resolves Condorcet cycles using
    /// the Schulze widest-beatpath method (`p[A, B] > p[B, A]`).
    CondorcetSchulze,
    /// Classic linear Borda count (`N - 1 - rank` points).
    BordaStandard,
    /// Dowdall harmonic Borda variant (`1 / (rank + 1)` points), favoring strong first-place consensus.
    BordaDowdall,
    /// Instant-Runoff / Ranked-Choice Voting (IRV) iteratively eliminating the lowest first-choice
    /// candidate until an absolute majority (`> 50%`) is reached.
    InstantRunoff,
    /// Approval voting selecting the candidate approved by the largest number of voters.
    Approval,
    /// Brier-calibrated log-odds confidence-weighted plurality over top-choice votes.
    ConfidenceWeightedPlurality,
}

/// Round-by-round tally snapshot produced during [`VotingRule::InstantRunoff`] elimination.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IrvRoundTrace {
    /// Zero-based IRV elimination round index.
    pub round_index: usize,
    /// First-preference vote totals among surviving candidates.
    pub tallies: BTreeMap<String, f64>,
    /// Candidate eliminated at the end of this round (`None` on the final winning round).
    pub eliminated: Option<String>,
}

/// Full election tally, Condorcet diagnostics, Smith set, and winner produced by [`VotingEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ElectionOutcome {
    /// Voting rule used to determine `winner`.
    pub rule: VotingRule,
    /// Winning candidate ID.
    pub winner: String,
    /// Complete social ranking from 1st place to last place paired with rule-specific scores.
    pub ranked_scores: Vec<(String, f64)>,
    /// Pure Condorcet winner (beats every other candidate strictly in head-to-head ballots), if one exists.
    pub pure_condorcet_winner: Option<String>,
    /// Minimal non-empty dominant cycle/winner set (Smith Set) where every member beats every non-member.
    pub smith_set: Vec<String>,
    /// Pairwise head-to-head win matrix `pairwise_wins[A][B]` (voters preferring `A` over `B`).
    pub pairwise_wins: BTreeMap<String, BTreeMap<String, f64>>,
    /// IRV elimination history (populated when `rule == VotingRule::InstantRunoff`).
    pub irv_rounds: Vec<IrvRoundTrace>,
}

/// Multi-mechanism social choice voting engine.
#[derive(Debug, Clone, Default)]
pub struct VotingEngine {
    weight_pairwise_by_confidence: bool,
}

impl VotingEngine {
    /// Creates a standard unweighted one-agent-one-vote [`VotingEngine`] (except when running
    /// [`VotingRule::ConfidenceWeightedPlurality`], which always uses calibrated epistemic weights).
    pub fn new() -> Self {
        Self {
            weight_pairwise_by_confidence: false,
        }
    }

    /// Weights every ballot in Condorcet/Borda/IRV/Approval by [`RankedBallot::calibrated_epistemic_weight`].
    pub fn with_epistemic_ballot_weighting(mut self, enabled: bool) -> Self {
        self.weight_pairwise_by_confidence = enabled;
        self
    }

    /// Tallies `ballots` over `candidates` under `rule` and computes Condorcet & Smith-set diagnostics.
    pub fn tally(
        &self,
        candidates: &[String],
        ballots: &[RankedBallot],
        rule: VotingRule,
    ) -> A2aResult<ElectionOutcome> {
        let unique_cands = deduplicate_candidates(candidates, ballots)?;
        let n = unique_cands.len();
        let idx_map: BTreeMap<&str, usize> = unique_cands
            .iter()
            .enumerate()
            .map(|(i, c)| (c.as_str(), i))
            .collect();

        let d_matrix = self.build_pairwise_matrix(&unique_cands, &idx_map, ballots);
        let pure_condorcet_winner = find_pure_condorcet(&unique_cands, &d_matrix);
        let (schulze_paths, schulze_scores) = solve_schulze_beatpaths(n, &d_matrix);
        let smith_set = compute_smith_set(&unique_cands, &d_matrix, &schulze_paths);
        let borda_tiebreak = self.compute_borda_scores(&unique_cands, ballots, false);

        let mut irv_rounds = Vec::new();
        let mut ranked_scores: Vec<(String, f64)> = match rule {
            VotingRule::CondorcetSchulze => unique_cands
                .iter()
                .enumerate()
                .map(|(i, c)| (c.clone(), schulze_scores[i]))
                .collect(),
            VotingRule::BordaStandard => self
                .compute_borda_scores(&unique_cands, ballots, false)
                .into_iter()
                .collect(),
            VotingRule::BordaDowdall => self
                .compute_borda_scores(&unique_cands, ballots, true)
                .into_iter()
                .collect(),
            VotingRule::InstantRunoff => {
                let (scores, rounds) =
                    self.run_instant_runoff(&unique_cands, ballots, &borda_tiebreak);
                irv_rounds = rounds;
                scores
            }
            VotingRule::Approval => self
                .compute_approval_scores(&unique_cands, ballots)
                .into_iter()
                .collect(),
            VotingRule::ConfidenceWeightedPlurality => {
                compute_confidence_plurality(&unique_cands, ballots)
                    .into_iter()
                    .collect()
            }
        };

        ranked_scores.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| {
                    let ba = borda_tiebreak.get(&a.0).copied().unwrap_or(0.0);
                    let bb = borda_tiebreak.get(&b.0).copied().unwrap_or(0.0);
                    bb.partial_cmp(&ba).unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.0.cmp(&b.0))
        });

        let mut pairwise_wins = BTreeMap::new();
        for (i, ci) in unique_cands.iter().enumerate() {
            let mut row = BTreeMap::new();
            for (j, cj) in unique_cands.iter().enumerate() {
                if i != j {
                    row.insert(cj.clone(), d_matrix[i][j]);
                }
            }
            pairwise_wins.insert(ci.clone(), row);
        }

        Ok(ElectionOutcome {
            rule,
            winner: ranked_scores[0].0.clone(),
            ranked_scores,
            pure_condorcet_winner,
            smith_set,
            pairwise_wins,
            irv_rounds,
        })
    }

    fn ballot_weight(&self, ballot: &RankedBallot) -> f64 {
        if self.weight_pairwise_by_confidence {
            ballot.calibrated_epistemic_weight()
        } else {
            1.0
        }
    }

    fn build_pairwise_matrix(
        &self,
        candidates: &[String],
        idx_map: &BTreeMap<&str, usize>,
        ballots: &[RankedBallot],
    ) -> Vec<Vec<f64>> {
        let n = candidates.len();
        let mut d = vec![vec![0.0_f64; n]; n];

        for ballot in ballots {
            let w = self.ballot_weight(ballot);
            // Rank position for each candidate (`usize::MAX` if unranked).
            let mut pos = vec![usize::MAX; n];
            for (rank_idx, cid) in ballot.ranking.iter().enumerate() {
                if let Some(&c_idx) = idx_map.get(cid.as_str())
                    && pos[c_idx] == usize::MAX
                {
                    pos[c_idx] = rank_idx;
                }
            }
            for i in 0..n {
                for j in (i + 1)..n {
                    if pos[i] < pos[j] {
                        d[i][j] += w;
                    } else if pos[j] < pos[i] {
                        d[j][i] += w;
                    }
                }
            }
        }
        d
    }

    fn compute_borda_scores(
        &self,
        candidates: &[String],
        ballots: &[RankedBallot],
        dowdall_harmonic: bool,
    ) -> BTreeMap<String, f64> {
        let n = candidates.len();
        let mut scores: BTreeMap<String, f64> =
            candidates.iter().map(|c| (c.clone(), 0.0)).collect();

        for ballot in ballots {
            let w = self.ballot_weight(ballot);
            let mut seen = BTreeSet::new();
            for (rank_idx, cid) in ballot.ranking.iter().enumerate() {
                if scores.contains_key(cid) && seen.insert(cid.as_str()) {
                    let pts = if dowdall_harmonic {
                        1.0 / (rank_idx as f64 + 1.0)
                    } else {
                        (n.saturating_sub(1 + rank_idx)) as f64
                    };
                    if let Some(entry) = scores.get_mut(cid) {
                        *entry += w * pts;
                    }
                }
            }
        }
        scores
    }

    fn compute_approval_scores(
        &self,
        candidates: &[String],
        ballots: &[RankedBallot],
    ) -> BTreeMap<String, f64> {
        let mut scores: BTreeMap<String, f64> =
            candidates.iter().map(|c| (c.clone(), 0.0)).collect();
        for ballot in ballots {
            let w = self.ballot_weight(ballot);
            for approved in &ballot.approved_candidates {
                if let Some(entry) = scores.get_mut(approved) {
                    *entry += w;
                }
            }
        }
        scores
    }

    fn run_instant_runoff(
        &self,
        candidates: &[String],
        ballots: &[RankedBallot],
        borda_tiebreak: &BTreeMap<String, f64>,
    ) -> (Vec<(String, f64)>, Vec<IrvRoundTrace>) {
        let mut active: BTreeSet<String> = candidates.iter().cloned().collect();
        let mut rounds = Vec::new();
        let mut elimination_order: Vec<(String, f64)> = Vec::new();
        let mut round_idx = 0_usize;

        while active.len() > 1 {
            let mut tallies: BTreeMap<String, f64> =
                active.iter().map(|c| (c.clone(), 0.0)).collect();
            let mut total_active_votes = 0.0;

            for ballot in ballots {
                let w = self.ballot_weight(ballot);
                if let Some(top) = ballot.ranking.iter().find(|c| active.contains(*c))
                    && let Some(slot) = tallies.get_mut(top)
                {
                    *slot += w;
                    total_active_votes += w;
                }
            }

            if let Some((maj_cand, &maj_votes)) = tallies
                .iter()
                .max_by(|a, b| a.1.partial_cmp(b.1).unwrap_or(std::cmp::Ordering::Equal))
                && total_active_votes > 0.0
                && maj_votes > 0.5 * total_active_votes
            {
                let winner_id = maj_cand.clone();
                rounds.push(IrvRoundTrace {
                    round_index: round_idx,
                    tallies: tallies.clone(),
                    eliminated: None,
                });
                let mut rest: Vec<(String, f64)> = tallies
                    .into_iter()
                    .filter(|(c, _)| c != &winner_id)
                    .collect();
                rest.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                for ( rank_offset, (cid, v)) in rest.into_iter().enumerate() {
                    elimination_order.push((
                        cid,
                        (elimination_order.len() + rank_offset + 1) as f64 + v * 1e-4,
                    ));
                }
                elimination_order.push((winner_id, (candidates.len() + 10) as f64 + maj_votes));
                return (elimination_order, rounds);
            }

            // Eliminate candidate with lowest tally (breaking ties against lowest Borda score).
            let lowest = tallies
                .iter()
                .min_by(|a, b| {
                    a.1.partial_cmp(b.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                        .then_with(|| {
                            let ba = borda_tiebreak.get(a.0).copied().unwrap_or(0.0);
                            let bb = borda_tiebreak.get(b.0).copied().unwrap_or(0.0);
                            ba.partial_cmp(&bb).unwrap_or(std::cmp::Ordering::Equal)
                        })
                        .then_with(|| b.0.cmp(a.0))
                })
                .map(|(k, v)| (k.clone(), *v))
                .expect("active.len() > 1");

            active.remove(&lowest.0);
            elimination_order.push((
                lowest.0.clone(),
                elimination_order.len() as f64 + lowest.1 * 1e-4,
            ));
            rounds.push(IrvRoundTrace {
                round_index: round_idx,
                tallies,
                eliminated: Some(lowest.0),
            });
            round_idx += 1;
        }

        if let Some(survivor) = active.into_iter().next() {
            elimination_order.push((survivor, (candidates.len() + 10) as f64));
        }
        (elimination_order, rounds)
    }
}

fn deduplicate_candidates(
    declared: &[String],
    ballots: &[RankedBallot],
) -> A2aResult<Vec<String>> {
    if ballots.is_empty() {
        return Err(A2aError::Consensus(
            "cannot run VotingEngine with zero ballots".to_owned(),
        ));
    }
    let mut set = BTreeSet::new();
    for c in declared {
        if !c.trim().is_empty() {
            set.insert(c.clone());
        }
    }
    for b in ballots {
        for c in &b.ranking {
            if !c.trim().is_empty() {
                set.insert(c.clone());
            }
        }
        for c in &b.approved_candidates {
            if !c.trim().is_empty() {
                set.insert(c.clone());
            }
        }
    }
    if set.is_empty() {
        return Err(A2aError::Consensus(
            "election has zero non-empty candidates".to_owned(),
        ));
    }
    Ok(set.into_iter().collect())
}

fn find_pure_condorcet(candidates: &[String], d: &[Vec<f64>]) -> Option<String> {
    let n = candidates.len();
    for i in 0..n {
        if (0..n).all(|j| i == j || d[i][j] > d[j][i]) {
            return Some(candidates[i].clone());
        }
    }
    None
}

/// Floyd-Warshall Schulze widest-beatpath algorithm (`O(N^3)`).
fn solve_schulze_beatpaths(n: usize, d: &[Vec<f64>]) -> (Vec<Vec<f64>>, Vec<f64>) {
    let mut p = vec![vec![0.0_f64; n]; n];
    for i in 0..n {
        for j in 0..n {
            if i != j && d[i][j] > d[j][i] {
                p[i][j] = d[i][j];
            }
        }
    }
    for i in 0..n {
        for j in 0..n {
            if i == j {
                continue;
            }
            for k in 0..n {
                if i != k && j != k {
                    let via_i = p[j][i].min(p[i][k]);
                    if via_i > p[j][k] {
                        p[j][k] = via_i;
                    }
                }
            }
        }
    }

    // Score each candidate by number of Schulze pairwise beatpath victories + normalized margin.
    let mut scores = vec![0.0_f64; n];
    for i in 0..n {
        let mut wins = 0.0;
        let mut margin_bonus = 0.0;
        for j in 0..n {
            if i == j {
                continue;
            }
            if p[i][j] > p[j][i] {
                wins += 1.0;
                margin_bonus += (p[i][j] - p[j][i]) * 1e-4;
            } else if (p[i][j] - p[j][i]).abs() <= 1e-12 {
                wins += 0.5;
            }
        }
        scores[i] = wins + margin_bonus;
    }
    (p, scores)
}

fn compute_smith_set(
    candidates: &[String],
    d: &[Vec<f64>],
    schulze_p: &[Vec<f64>],
) -> Vec<String> {
    let n = candidates.len();
    // Candidate `i` is in the Schwartz/Smith dominant set if transitive closure of `d[a][b] >= d[b][a]`
    // reaches every other candidate, or under Schulze beatpaths no `j` strictly beats `i` without rematch.
    let mut reach = vec![vec![false; n]; n];
    for i in 0..n {
        reach[i][i] = true;
        for j in 0..n {
            if i != j && d[i][j] >= d[j][i] {
                reach[i][j] = true;
            }
        }
    }
    for k in 0..n {
        for i in 0..n {
            for j in 0..n {
                if reach[i][k] && reach[k][j] {
                    reach[i][j] = true;
                }
            }
        }
    }

    let mut smith: Vec<String> = (0..n)
        .filter(|&i| (0..n).all(|j| reach[i][j]))
        .map(|i| candidates[i].clone())
        .collect();

    if smith.is_empty() {
        for i in 0..n {
            if (0..n).all(|j| i == j || schulze_p[i][j] >= schulze_p[j][i]) {
                smith.push(candidates[i].clone());
            }
        }
    }
    smith
}

fn compute_confidence_plurality(
    candidates: &[String],
    ballots: &[RankedBallot],
) -> BTreeMap<String, f64> {
    let mut scores: BTreeMap<String, f64> =
        candidates.iter().map(|c| (c.clone(), 0.0)).collect();
    for ballot in ballots {
        if let Some(first) = ballot.ranking.first()
            && let Some(slot) = scores.get_mut(first)
        {
            *slot += ballot.calibrated_epistemic_weight();
        }
    }
    scores
}
