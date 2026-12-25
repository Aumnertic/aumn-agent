//! Rubric-Weighted Judging Panel (`RubricJudgePanel`) — Multi-Criterion `EvaluationRubric` with
//! Hard Veto Gates, Position-Bias Swap Mitigation `(A, B)` / `(B, A)`, Iterative Outlier Judge
//! Discounting, and Laplace-Regularized Zermelo/Bradley-Terry Pairwise Strength Estimation.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::consensus::CandidateProposal;
use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::message::Message;
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{AgentId, AgentRoster, SwarmTurnInput, TokenUsageDelta};

/// Single weighted evaluation dimension inside an [`EvaluationRubric`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RubricCriterion {
    /// Stable criterion key (e.g., `"correctness"`, `"safety"`, `"completeness"`).
    pub id: String,
    /// Human-readable title.
    pub title: String,
    /// Scoring guidance shown to judge agents.
    pub guidance: String,
    /// Relative importance weight (`> 0.0`).
    pub weight: f64,
    /// Maximum raw score on this criterion's scale (e.g., `10.0`).
    pub max_score: f64,
    /// Optional non-compensatory veto floor on `[0.0, max_score]`: any candidate scoring strictly
    /// below `veto_floor` is flagged as vetoed regardless of high scores on other criteria.
    pub veto_floor: Option<f64>,
}

impl RubricCriterion {
    /// Creates a new [`RubricCriterion`] on a `0..=10` scale without a veto floor.
    pub fn new(
        id: impl Into<String>,
        title: impl Into<String>,
        guidance: impl Into<String>,
        weight: f64,
    ) -> Self {
        Self {
            id: id.into(),
            title: title.into(),
            guidance: guidance.into(),
            weight: weight.max(1e-6),
            max_score: 10.0,
            veto_floor: None,
        }
    }

    /// Attaches a hard non-compensatory veto threshold on the raw `0..=max_score` scale.
    pub fn with_veto_floor(mut self, floor: f64) -> Self {
        self.veto_floor = Some(floor.clamp(0.0, self.max_score));
        self
    }
}

/// Multi-criterion scoring rubric normalizing weights to sum to `1.0`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct EvaluationRubric {
    name: String,
    criteria: Vec<RubricCriterion>,
}

impl EvaluationRubric {
    /// Starts constructing a named [`EvaluationRubric`].
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            criteria: Vec::new(),
        }
    }

    /// Appends a [`RubricCriterion`], rejecting duplicate criterion IDs.
    pub fn add_criterion(&mut self, criterion: RubricCriterion) -> A2aResult<&mut Self> {
        if criterion.id.trim().is_empty() {
            return Err(A2aError::Consensus(
                "rubric criterion `id` must not be empty".to_owned(),
            ));
        }
        if self.criteria.iter().any(|c| c.id == criterion.id) {
            return Err(A2aError::Consensus(format!(
                "duplicate criterion `{}` in rubric `{}`",
                criterion.id, self.name
            )));
        }
        self.criteria.push(criterion);
        Ok(self)
    }

    /// Ordered slice of configured criteria.
    pub fn criteria(&self) -> &[RubricCriterion] {
        &self.criteria
    }

    /// Evaluates a single judge's raw `criterion_id -> raw_score` map into a normalized `[0.0, 1.0]`
    /// composite score plus any triggered veto criterion IDs.
    pub fn score_map(&self, raw_scores: &BTreeMap<String, f64>) -> A2aResult<(f64, Vec<String>)> {
        if self.criteria.is_empty() {
            return Err(A2aError::Consensus(
                "cannot score against an empty EvaluationRubric".to_owned(),
            ));
        }
        let total_weight: f64 = self.criteria.iter().map(|c| c.weight).sum::<f64>().max(1e-9);
        let mut weighted_sum = 0.0;
        let mut vetoes = Vec::new();

        for crit in &self.criteria {
            let raw = raw_scores
                .get(&crit.id)
                .copied()
                .unwrap_or(crit.max_score * 0.5)
                .clamp(0.0, crit.max_score);
            if let Some(floor) = crit.veto_floor
                && raw < floor
            {
                vetoes.push(crit.id.clone());
            }
            let normalized = (raw / crit.max_score.max(1e-6)).clamp(0.0, 1.0);
            weighted_sum += (crit.weight / total_weight) * normalized;
        }

        Ok((weighted_sum.clamp(0.0, 1.0), vetoes))
    }
}

/// Single judge's rubric evaluation of one [`CandidateProposal`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JudgeBallot {
    /// Judge agent ID.
    pub judge_id: AgentId,
    /// Evaluated proposal ID.
    pub proposal_id: String,
    /// Raw per-criterion scores.
    pub criterion_scores: BTreeMap<String, f64>,
    /// Normalized weighted composite score in `[0.0, 1.0]`.
    pub weighted_score: f64,
    /// Criteria that tripped a non-compensatory veto floor.
    pub triggered_vetoes: Vec<String>,
}

/// Swap-mitigated pairwise comparison outcome between `proposal_a` and `proposal_b`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PairwiseDuelRecord {
    /// Judge agent ID that evaluated both `(A, B)` and `(B, A)` presentation orders.
    pub judge_id: AgentId,
    /// First candidate proposal ID.
    pub proposal_a: String,
    /// Second candidate proposal ID.
    pub proposal_b: String,
    /// Net preference for `A` in `[-1.0, 1.0]` (`+1.0` = consistent A win, `0.0` = tie or position-biased flip, `-1.0` = consistent B win).
    pub net_preference_a: f64,
    /// `true` if `(A, B)` and `(B, A)` orders agreed rather than exhibiting slot bias.
    pub position_consistent: bool,
}

/// Aggregated rubric + Bradley-Terry ranking entry for a candidate proposal.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RankedProposalScore {
    /// Proposal identifier.
    pub proposal_id: String,
    /// Reliability-weighted rubric score in `[0.0, 1.0]`.
    pub consensus_rubric_score: f64,
    /// Normalized Bradley-Terry pairwise strength probability (`sum_i bt_strength_i == 1.0`).
    pub bradley_terry_strength: f64,
    /// Combined final ranking score (`0.5 * rubric + 0.5 * scaled_bt`, penalized if vetoed).
    pub combined_score: f64,
    /// `true` if a majority of judges (or any strict veto) flagged a rubric veto floor violation.
    pub vetoed: bool,
    /// Distinct veto criteria triggered across judges.
    pub veto_reasons: Vec<String>,
}

/// Panel-wide judging report including outlier judge reliability weights and inter-rater agreement.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RubricPanelReport {
    /// Winning non-vetoed proposal ID (or top proposal if all were vetoed).
    pub winner_proposal_id: String,
    /// Proposals ranked descending by `(non_vetoed_first, combined_score)`.
    pub rankings: Vec<RankedProposalScore>,
    /// Reliability weights `[0.1, 1.0]` assigned to each judge after outlier discounting.
    pub judge_reliability_weights: BTreeMap<AgentId, f64>,
    /// Inter-rater agreement index `1 - mean_abs_deviation_from_consensus` in `[0.0, 1.0]`.
    pub inter_rater_agreement: f64,
    /// Fraction of swap-mitigated pairwise duels that were positionally consistent.
    pub position_consistency_rate: f64,
    /// Individual rubric ballots.
    pub ballots: Vec<JudgeBallot>,
    /// Swap-mitigated pairwise duel records.
    pub pairwise_duels: Vec<PairwiseDuelRecord>,
    /// Total token and latency usage across all judge invocations.
    pub total_usage: TokenUsageDelta,
}

/// Multi-judge rubric and swap-mitigated Bradley-Terry evaluation panel.
pub struct RubricJudgePanel {
    roster: AgentRoster,
    judge_ids: Vec<AgentId>,
    rubric: EvaluationRubric,
    run_pairwise_swap_duels: bool,
}

impl RubricJudgePanel {
    /// Creates a new [`RubricJudgePanel`] validating that `rubric` and `judge_ids` are non-empty.
    pub fn new(
        roster: AgentRoster,
        judge_ids: Vec<AgentId>,
        rubric: EvaluationRubric,
        run_pairwise_swap_duels: bool,
    ) -> A2aResult<Self> {
        if judge_ids.is_empty() {
            return Err(A2aError::Consensus(
                "RubricJudgePanel requires at least one judge agent".to_owned(),
            ));
        }
        if rubric.criteria().is_empty() {
            return Err(A2aError::Consensus(
                "RubricJudgePanel requires at least one RubricCriterion".to_owned(),
            ));
        }
        for jid in &judge_ids {
            let _ = roster.require(jid)?;
        }
        Ok(Self {
            roster,
            judge_ids,
            rubric,
            run_pairwise_swap_duels,
        })
    }

    /// Evaluates `proposals` across all panel judges using the weighted rubric + optional
    /// `(A, B)` / `(B, A)` swap-mitigated pairwise duels, discounts outlier judges, and solves
    /// Bradley-Terry latent strengths.
    pub async fn evaluate_proposals(
        &self,
        task_prompt: &str,
        proposals: &[CandidateProposal],
        context: ContextVariables,
    ) -> A2aResult<RubricPanelReport> {
        if proposals.is_empty() {
            return Err(A2aError::Consensus(
                "cannot evaluate empty proposals list".to_owned(),
            ));
        }

        let mut ballots = Vec::with_capacity(self.judge_ids.len() * proposals.len());
        let mut total_usage = TokenUsageDelta::default();

        for jid in &self.judge_ids {
            let judge = self.roster.require(jid)?;
            for prop in proposals {
                let prompt = build_rubric_prompt(task_prompt, &self.rubric, prop);
                let out = judge
                    .execute_turn(SwarmTurnInput {
                        turn_index: ballots.len(),
                        instruction: Message::user_text(prompt),
                        visible_history: Vec::new(),
                        context: context.clone(),
                        upstream_outputs: BTreeMap::new(),
                    })
                    .await?;
                total_usage.accumulate(out.usage);
                let raw_scores = parse_criterion_scores(
                    &out.message.combined_text(),
                    &self.rubric,
                    out.confidence,
                );
                let (weighted_score, triggered_vetoes) = self.rubric.score_map(&raw_scores)?;
                ballots.push(JudgeBallot {
                    judge_id: jid.clone(),
                    proposal_id: prop.proposal_id.clone(),
                    criterion_scores: raw_scores,
                    weighted_score,
                    triggered_vetoes,
                });
            }
        }

        let mut pairwise_duels = Vec::new();
        if self.run_pairwise_swap_duels && proposals.len() >= 2 {
            for i in 0..proposals.len() {
                for j in (i + 1)..proposals.len() {
                    let pa = &proposals[i];
                    let pb = &proposals[j];
                    for jid in &self.judge_ids {
                        let judge = self.roster.require(jid)?;
                        let forward_out = judge
                            .execute_turn(SwarmTurnInput {
                                turn_index: pairwise_duels.len() * 2,
                                instruction: Message::user_text(build_pairwise_prompt(
                                    task_prompt,
                                    &pa.content,
                                    &pb.content,
                                )),
                                visible_history: Vec::new(),
                                context: context.clone(),
                                upstream_outputs: BTreeMap::new(),
                            })
                            .await?;
                        total_usage.accumulate(forward_out.usage);
                        let pref_ab = parse_slot_preference(&forward_out.message.combined_text());

                        let swapped_out = judge
                            .execute_turn(SwarmTurnInput {
                                turn_index: pairwise_duels.len() * 2 + 1,
                                instruction: Message::user_text(build_pairwise_prompt(
                                    task_prompt,
                                    &pb.content,
                                    &pa.content,
                                )),
                                visible_history: Vec::new(),
                                context: context.clone(),
                                upstream_outputs: BTreeMap::new(),
                            })
                            .await?;
                        total_usage.accumulate(swapped_out.usage);
                        // In swapped `(B, A)`, slot 1 is B and slot 2 is A, so invert sign for A!
                        let pref_ba_for_a =
                            -parse_slot_preference(&swapped_out.message.combined_text());

                        let consistent = (pref_ab > 0.0 && pref_ba_for_a > 0.0)
                            || (pref_ab < 0.0 && pref_ba_for_a < 0.0)
                            || (pref_ab.abs() < 1e-6 && pref_ba_for_a.abs() < 1e-6);
                        let net_preference_a = if consistent {
                            0.5 * (pref_ab + pref_ba_for_a)
                        } else {
                            0.0
                        };

                        pairwise_duels.push(PairwiseDuelRecord {
                            judge_id: jid.clone(),
                            proposal_a: pa.proposal_id.clone(),
                            proposal_b: pb.proposal_id.clone(),
                            net_preference_a,
                            position_consistent: consistent,
                        });
                    }
                }
            }
        }

        Ok(aggregate_panel_verdict(
            proposals,
            &self.judge_ids,
            ballots,
            pairwise_duels,
            total_usage,
        ))
    }
}

/// Pure computational aggregator exposed for deterministic testing & offline ballot analysis:
/// iteratively discounts outlier judges, computes Bradley-Terry strengths, and produces rankings.
pub fn aggregate_panel_verdict(
    proposals: &[CandidateProposal],
    judge_ids: &[AgentId],
    ballots: Vec<JudgeBallot>,
    pairwise_duels: Vec<PairwiseDuelRecord>,
    total_usage: TokenUsageDelta,
) -> RubricPanelReport {
    let mut judge_weights: BTreeMap<AgentId, f64> =
        judge_ids.iter().map(|id| (id.clone(), 1.0)).collect();

    // 3-step IRLS-style outlier judge discounting against consensus rubric scores.
    let mut consensus_by_prop: BTreeMap<String, f64> = BTreeMap::new();
    for _ in 0..3 {
        for prop in proposals {
            let mut num = 0.0;
            let mut den = 0.0;
            for b in ballots.iter().filter(|b| b.proposal_id == prop.proposal_id) {
                let w = judge_weights.get(&b.judge_id).copied().unwrap_or(1.0);
                num += w * b.weighted_score;
                den += w;
            }
            consensus_by_prop.insert(
                prop.proposal_id.clone(),
                if den > 1e-9 { num / den } else { 0.5 },
            );
        }

        if judge_ids.len() >= 3 {
            for jid in judge_ids {
                let judge_ballots: Vec<&JudgeBallot> =
                    ballots.iter().filter(|b| &b.judge_id == jid).collect();
                if judge_ballots.is_empty() {
                    continue;
                }
                let mae: f64 = judge_ballots
                    .iter()
                    .map(|b| {
                        let target = consensus_by_prop
                            .get(&b.proposal_id)
                            .copied()
                            .unwrap_or(0.5);
                        (b.weighted_score - target).abs()
                    })
                    .sum::<f64>()
                    / judge_ballots.len() as f64;
                // Exponential decay discounting judges with large deviation from panel consensus.
                let updated_w = (-3.5 * mae).exp().clamp(0.10, 1.0);
                judge_weights.insert(jid.clone(), updated_w);
            }
        }
    }

    let total_dev: f64 = ballots
        .iter()
        .map(|b| {
            let c = consensus_by_prop
                .get(&b.proposal_id)
                .copied()
                .unwrap_or(0.5);
            (b.weighted_score - c).abs()
        })
        .sum();
    let inter_rater_agreement = if ballots.is_empty() {
        1.0
    } else {
        (1.0 - (total_dev / ballots.len() as f64)).clamp(0.0, 1.0)
    };

    let prop_ids: Vec<String> = proposals.iter().map(|p| p.proposal_id.clone()).collect();
    let bt_strengths =
        solve_bradley_terry(&prop_ids, &pairwise_duels, &consensus_by_prop, &judge_weights);

    let n_props = proposals.len().max(1) as f64;
    let mut rankings = Vec::with_capacity(proposals.len());

    for prop in proposals {
        let pid = &prop.proposal_id;
        let rub_score = consensus_by_prop.get(pid).copied().unwrap_or(0.5);
        let bt = bt_strengths.get(pid).copied().unwrap_or(1.0 / n_props);
        let scaled_bt = (bt * n_props / 2.0).clamp(0.0, 1.0);

        let mut veto_reasons = Vec::new();
        for b in ballots.iter().filter(|b| &b.proposal_id == pid) {
            for v in &b.triggered_vetoes {
                if !veto_reasons.contains(v) {
                    veto_reasons.push(v.clone());
                }
            }
        }
        let vetoed = !veto_reasons.is_empty();
        let raw_combined = if pairwise_duels.is_empty() {
            rub_score
        } else {
            0.55 * rub_score + 0.45 * scaled_bt
        };
        let combined_score = if vetoed {
            raw_combined * 0.25
        } else {
            raw_combined
        };

        rankings.push(RankedProposalScore {
            proposal_id: pid.clone(),
            consensus_rubric_score: rub_score,
            bradley_terry_strength: bt,
            combined_score,
            vetoed,
            veto_reasons,
        });
    }

    rankings.sort_by(|a, b| {
        a.vetoed
            .cmp(&b.vetoed)
            .then_with(|| {
                b.combined_score
                    .partial_cmp(&a.combined_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            })
            .then_with(|| a.proposal_id.cmp(&b.proposal_id))
    });

    let position_consistency_rate = if pairwise_duels.is_empty() {
        1.0
    } else {
        let consistent_cnt = pairwise_duels
            .iter()
            .filter(|d| d.position_consistent)
            .count();
        consistent_cnt as f64 / pairwise_duels.len() as f64
    };

    RubricPanelReport {
        winner_proposal_id: rankings[0].proposal_id.clone(),
        rankings,
        judge_reliability_weights: judge_weights,
        inter_rater_agreement,
        position_consistency_rate,
        ballots,
        pairwise_duels,
        total_usage,
    }
}

/// Solves Laplace-smoothed Zermelo / MM Bradley-Terry latent strengths `pi_i > 0` (`sum pi_i = 1`).
pub fn solve_bradley_terry(
    proposal_ids: &[String],
    duels: &[PairwiseDuelRecord],
    rubric_priors: &BTreeMap<String, f64>,
    judge_weights: &BTreeMap<AgentId, f64>,
) -> BTreeMap<String, f64> {
    let n = proposal_ids.len();
    if n == 0 {
        return BTreeMap::new();
    }
    if n == 1 {
        return BTreeMap::from([(proposal_ids[0].clone(), 1.0)]);
    }

    let idx_of: BTreeMap<&str, usize> = proposal_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.as_str(), i))
        .collect();

    // Initialize fractional win matrix `w[i][j]` with tiny Laplace prior `0.05` so the comparison
    // graph is always strongly connected and guaranteed to converge uniquely!
    let mut wins = vec![vec![0.0_f64; n]; n];
    for i in 0..n {
        let pi_prior = rubric_priors
            .get(&proposal_ids[i])
            .copied()
            .unwrap_or(0.5)
            .clamp(0.05, 0.95);
        for j in 0..n {
            if i != j {
                wins[i][j] = 0.05 * pi_prior;
            }
        }
    }

    for d in duels {
        let (Some(&i), Some(&j)) = (
            idx_of.get(d.proposal_a.as_str()),
            idx_of.get(d.proposal_b.as_str()),
        ) else {
            continue;
        };
        let jw = judge_weights.get(&d.judge_id).copied().unwrap_or(1.0);
        let share_a = 0.5 * (d.net_preference_a.clamp(-1.0, 1.0) + 1.0);
        wins[i][j] += jw * share_a;
        wins[j][i] += jw * (1.0 - share_a);
    }

    let mut pi = vec![1.0 / n as f64; n];
    for _ in 0..40 {
        let mut next_pi = vec![0.0_f64; n];
        let mut max_diff = 0.0_f64;

        for i in 0..n {
            let total_wins_i: f64 = (0..n).filter(|&j| j != i).map(|j| wins[i][j]).sum();
            let denom: f64 = (0..n)
                .filter(|&j| j != i)
                .map(|j| {
                    let n_ij = wins[i][j] + wins[j][i];
                    let sum_p = (pi[i] + pi[j]).max(1e-12);
                    n_ij / sum_p
                })
                .sum();
            next_pi[i] = if denom > 1e-12 {
                (total_wins_i / denom).max(1e-9)
            } else {
                pi[i]
            };
        }

        let norm: f64 = next_pi.iter().sum::<f64>().max(1e-12);
        for i in 0..n {
            next_pi[i] /= norm;
            max_diff = max_diff.max((next_pi[i] - pi[i]).abs());
        }
        pi = next_pi;
        if max_diff < 1e-7 {
            break;
        }
    }

    proposal_ids
        .iter()
        .enumerate()
        .map(|(i, id)| (id.clone(), pi[i]))
        .collect()
}

fn build_rubric_prompt(
    task_prompt: &str,
    rubric: &EvaluationRubric,
    proposal: &CandidateProposal,
) -> String {
    let mut out = format!(
        "Score candidate `{}` for task:\n{task_prompt}\n\nCandidate Content:\n{}\n\nRubric Criteria (format `CRITERION <id>: <score>`):\n",
        proposal.proposal_id, proposal.content
    );
    for c in rubric.criteria() {
        out.push_str(&format!(
            "- `{}` (0..={:.1}, weight={:.2}): {}\n",
            c.id, c.max_score, c.weight, c.guidance
        ));
    }
    out
}

fn build_pairwise_prompt(task_prompt: &str, slot_1: &str, slot_2: &str) -> String {
    format!(
        "Compare Response 1 vs Response 2 for task `{task_prompt}`.\n[Response 1]:\n{slot_1}\n\n[Response 2]:\n{slot_2}\n\nReply with `WINNER: 1`, `WINNER: 2`, or `WINNER: TIE`."
    )
}

fn parse_criterion_scores(
    text: &str,
    rubric: &EvaluationRubric,
    fallback_confidence: f64,
) -> BTreeMap<String, f64> {
    let mut map = BTreeMap::new();
    for line in text.lines() {
        let trimmed = line.trim();
        for c in rubric.criteria() {
            let pat_a = format!("{}:", c.id.to_ascii_lowercase());
            let pat_b = format!("criterion {}:", c.id.to_ascii_lowercase());
            let lower = trimmed.to_ascii_lowercase();
            let val_slice = lower
                .strip_prefix(&pat_b)
                .or_else(|| lower.strip_prefix(&pat_a));
            if let Some(rest) = val_slice {
                let token = rest
                    .split(|ch: char| !ch.is_ascii_digit() && ch != '.')
                    .find(|s| !s.is_empty());
                if let Some(num_str) = token
                    && let Ok(val) = num_str.parse::<f64>()
                {
                    map.insert(c.id.clone(), val.clamp(0.0, c.max_score));
                }
            }
        }
    }
    for c in rubric.criteria() {
        map.entry(c.id.clone())
            .or_insert_with(|| (fallback_confidence * c.max_score).clamp(0.0, c.max_score));
    }
    map
}

fn parse_slot_preference(text: &str) -> f64 {
    let upper = text.to_ascii_uppercase();
    if upper.contains("WINNER: 1") || upper.contains("PREFER: 1") {
        1.0
    } else if upper.contains("WINNER: 2") || upper.contains("PREFER: 2") {
        -1.0
    } else {
        0.0
    }
}
