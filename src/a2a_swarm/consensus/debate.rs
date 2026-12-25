//! Multi-Round Adversarial Debate Runtime (`AdversarialDebateArena`) — Opening Claims, Cross-
//! Examination Rebuttals, Structured Directive Extraction (`REBUT:`, `SUPPORT:`, `CONCEDE:`),
//! Dropped-Rebuttal Penalties, and Argument-Tree Grounded Verdict Synthesis.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::consensus::argument_tree::{
    ArgumentEvaluation, ArgumentNode, ArgumentNodeKind, ClaimRebuttalTree,
};
use crate::a2a_swarm::consensus::{ConsensusDiagnostics, mean_pairwise_text_similarity};
use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::message::Message;
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{AgentId, AgentRoster, SwarmTurnInput, TokenUsageDelta};

/// Dialectical stance assigned to a participant in [`AdversarialDebateArena`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DebaterStance {
    /// Proposes and defends the primary thesis.
    Affirmative,
    /// Challenges the primary thesis and defends an alternative hypothesis.
    Negative,
    /// Probes edge cases, counter-examples, and hidden assumptions across all sides.
    Skeptic,
}

impl DebaterStance {
    /// Human-readable role label injected into debate prompts.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Affirmative => "Affirmative",
            Self::Negative => "Negative",
            Self::Skeptic => "Skeptic",
        }
    }
}

/// Registered debater entry in [`AdversarialDebateArena`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebaterSeat {
    /// Agent ID in the shared [`AgentRoster`].
    pub agent_id: AgentId,
    /// Assigned dialectical stance.
    pub stance: DebaterStance,
}

impl DebaterSeat {
    /// Creates a new [`DebaterSeat`].
    pub fn new(agent_id: impl Into<String>, stance: DebaterStance) -> Self {
        Self {
            agent_id: agent_id.into(),
            stance,
        }
    }
}

/// Arena rules and convergence thresholds for [`AdversarialDebateArena`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebateConfig {
    /// Total rebuttal rounds executed after Round 0 opening claims (`>= 1`).
    pub rebuttal_rounds: usize,
    /// Optional impartial judge / moderator agent ID synthesizing the final verdict.
    pub judge_agent_id: Option<AgentId>,
    /// Score penalty subtracted per unanswered attack left on a debater's root claim.
    pub dropped_rebuttal_penalty: f64,
    /// Pairwise stance similarity threshold `[0.0, 1.0]` triggering early consensus exit.
    pub convergence_similarity_threshold: f64,
}

impl Default for DebateConfig {
    fn default() -> Self {
        Self {
            rebuttal_rounds: 2,
            judge_agent_id: None,
            dropped_rebuttal_penalty: 0.12,
            convergence_similarity_threshold: 0.90,
        }
    }
}

/// Chronological turn record emitted during a debate round.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebateTurnRecord {
    /// Round number (`0` = opening statements, `1..=rebuttal_rounds` = rebuttal & cross-exam).
    pub round_index: usize,
    /// Speaking debater agent ID.
    pub speaker_id: AgentId,
    /// Assigned stance.
    pub stance: DebaterStance,
    /// Argument node ID added to the [`ClaimRebuttalTree`] on this turn.
    pub created_node_id: String,
    /// Full natural-language speech text.
    pub speech: String,
    /// Whether the debater explicitly conceded to an opponent (`CONCEDE:`).
    pub conceded: bool,
}

/// Final scorecard for an individual debater after dialectical evaluation and dropped-argument penalties.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebaterScorecard {
    /// Debater agent ID.
    pub agent_id: AgentId,
    /// Root claim node ID defended by this debater.
    pub root_claim_id: String,
    /// Raw DF-QuAD posterior belief strength from [`ClaimRebuttalTree::evaluate`].
    pub raw_posterior_strength: f64,
    /// Number of unanswered attacks left on this debater's root claim.
    pub unanswered_attack_count: usize,
    /// Final net score after subtracting `dropped_rebuttal_penalty * unanswered_attack_count`.
    pub net_debate_score: f64,
}

/// Comprehensive outcome of [`AdversarialDebateArena::conduct_debate`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DebateVerdictReport {
    /// Motion or question debated.
    pub topic: String,
    /// Winning debater agent ID with the highest `net_debate_score`.
    pub winning_debater_id: AgentId,
    /// Winning root claim ID.
    pub winning_claim_id: String,
    /// Final verdict message (from `judge_agent_id` if configured, or winning claim synthesis).
    pub verdict_message: Message,
    /// Full structured [`ClaimRebuttalTree`] constructed during the debate.
    pub argument_tree: ClaimRebuttalTree,
    /// Grounded extension and DF-QuAD strengths over `argument_tree`.
    pub tree_evaluation: ArgumentEvaluation,
    /// Per-debater scorecards sorted descending by `net_debate_score`.
    pub scorecards: Vec<DebaterScorecard>,
    /// Chronological debate transcript.
    pub transcript: Vec<DebateTurnRecord>,
    /// Convergence diagnostics.
    pub diagnostics: ConsensusDiagnostics,
    /// Total token and latency usage.
    pub total_usage: TokenUsageDelta,
}

/// Orchestrates structured multi-round adversarial debates grounded in a [`ClaimRebuttalTree`].
pub struct AdversarialDebateArena {
    roster: AgentRoster,
    seats: Vec<DebaterSeat>,
    config: DebateConfig,
}

impl AdversarialDebateArena {
    /// Creates a new [`AdversarialDebateArena`] validating at least 2 debater seats.
    pub fn new(
        roster: AgentRoster,
        seats: Vec<DebaterSeat>,
        config: DebateConfig,
    ) -> A2aResult<Self> {
        if seats.len() < 2 {
            return Err(A2aError::Consensus(
                "AdversarialDebateArena requires at least 2 debaters".to_owned(),
            ));
        }
        for seat in &seats {
            let _ = roster.require(&seat.agent_id)?;
        }
        if let Some(ref judge_id) = config.judge_agent_id {
            let _ = roster.require(judge_id)?;
        }
        Ok(Self {
            roster,
            seats,
            config,
        })
    }

    /// Runs Round 0 opening claims, `rebuttal_rounds` of cross-examination & counter-rebuttals,
    /// evaluates Dung grounded extension + DF-QuAD belief propagation + dropped-rebuttal penalties,
    /// and synthesizes the final [`DebateVerdictReport`].
    pub async fn conduct_debate(
        &self,
        topic: &str,
        context: ContextVariables,
    ) -> A2aResult<DebateVerdictReport> {
        let mut tree = ClaimRebuttalTree::new();
        let mut root_claim_by_agent: BTreeMap<AgentId, String> = BTreeMap::new();
        let mut latest_node_by_agent: BTreeMap<AgentId, String> = BTreeMap::new();
        let mut transcript = Vec::new();
        let mut total_usage = TokenUsageDelta::default();

        // Round 0: Opening Root Claims
        for (seat_idx, seat) in self.seats.iter().enumerate() {
            let agent = self.roster.require(&seat.agent_id)?;
            let prompt = format!(
                "[Debate Opening — Role: {}]\nMotion: {topic}\nState your thesis clearly with supporting evidence.",
                seat.stance.as_str()
            );
            let out = agent
                .execute_turn(SwarmTurnInput {
                    turn_index: seat_idx,
                    instruction: Message::user_text(prompt),
                    visible_history: Vec::new(),
                    context: context.clone(),
                    upstream_outputs: BTreeMap::new(),
                })
                .await?;
            total_usage.accumulate(out.usage);
            let speech = out.message.combined_text();
            let claim_id = format!("claim-R0-{}", seat.agent_id);
            tree.add_root_claim(
                claim_id.clone(),
                seat.agent_id.clone(),
                speech.clone(),
                out.confidence,
                0,
            )?;
            root_claim_by_agent.insert(seat.agent_id.clone(), claim_id.clone());
            latest_node_by_agent.insert(seat.agent_id.clone(), claim_id.clone());
            transcript.push(DebateTurnRecord {
                round_index: 0,
                speaker_id: seat.agent_id.clone(),
                stance: seat.stance,
                created_node_id: claim_id,
                speech,
                conceded: false,
            });
        }

        // Rounds 1..=rebuttal_rounds: Cross-Examination, Rebuttals & Defense
        let mut rounds_executed = 1_usize;
        let mut early_stopped = false;

        for round in 1..=self.config.rebuttal_rounds {
            rounds_executed = round + 1;
            let mut round_speeches = Vec::with_capacity(self.seats.len());
            let mut concessions_in_round = 0_usize;

            for (seat_idx, seat) in self.seats.iter().enumerate() {
                let agent = self.roster.require(&seat.agent_id)?;
                let own_root = &root_claim_by_agent[&seat.agent_id];
                let unanswered = tree.unanswered_attacks_on(own_root);
                let unanswered_ids: Vec<String> =
                    unanswered.iter().map(|n| n.node_id.clone()).collect();

                let opposing_roots: Vec<(&AgentId, &String)> = root_claim_by_agent
                    .iter()
                    .filter(|(aid, _)| *aid != &seat.agent_id)
                    .collect();

                let prompt = build_rebuttal_prompt(
                    topic,
                    round,
                    seat,
                    &tree,
                    &unanswered_ids,
                    &opposing_roots,
                );

                let out = agent
                    .execute_turn(SwarmTurnInput {
                        turn_index: round * self.seats.len() + seat_idx,
                        instruction: Message::user_text(prompt),
                        visible_history: Vec::new(),
                        context: context.clone(),
                        upstream_outputs: BTreeMap::new(),
                    })
                    .await?;
                total_usage.accumulate(out.usage);

                let speech = out.message.combined_text();
                let (kind, target_id, conceded) = resolve_rebuttal_directive(
                    &speech,
                    own_root,
                    &unanswered_ids,
                    &opposing_roots,
                    &tree,
                );
                if conceded {
                    concessions_in_round += 1;
                }

                let node_id = format!("arg-R{round}-{}-{seat_idx}", seat.agent_id);
                tree.add_linked_argument(
                    ArgumentNode {
                        node_id: node_id.clone(),
                        author_agent: seat.agent_id.clone(),
                        kind,
                        statement: speech.clone(),
                        base_strength: out.confidence,
                        round_index: round,
                    },
                    &target_id,
                    out.confidence.clamp(0.2, 1.0),
                )?;

                latest_node_by_agent.insert(seat.agent_id.clone(), node_id.clone());
                round_speeches.push(speech.clone());
                transcript.push(DebateTurnRecord {
                    round_index: round,
                    speaker_id: seat.agent_id.clone(),
                    stance: seat.stance,
                    created_node_id: node_id,
                    speech,
                    conceded,
                });
            }

            let refs: Vec<&str> = round_speeches.iter().map(String::as_str).collect();
            let sim = mean_pairwise_text_similarity(&refs);
            if concessions_in_round > 0 || sim >= self.config.convergence_similarity_threshold {
                early_stopped = round < self.config.rebuttal_rounds;
                if early_stopped {
                    break;
                }
            }
        }

        let tree_evaluation = tree.evaluate(24);
        let mut scorecards = Vec::with_capacity(self.seats.len());
        for seat in &self.seats {
            let root_id = &root_claim_by_agent[&seat.agent_id];
            let raw_strength = tree_evaluation
                .posterior_strengths
                .get(root_id)
                .copied()
                .unwrap_or(0.5);
            let unanswered_cnt = tree.unanswered_attacks_on(root_id).len();
            let penalty = self.config.dropped_rebuttal_penalty * unanswered_cnt as f64;
            let net_score = (raw_strength - penalty).clamp(0.0, 1.0);
            scorecards.push(DebaterScorecard {
                agent_id: seat.agent_id.clone(),
                root_claim_id: root_id.clone(),
                raw_posterior_strength: raw_strength,
                unanswered_attack_count: unanswered_cnt,
                net_debate_score: net_score,
            });
        }

        scorecards.sort_by(|a, b| {
            b.net_debate_score
                .partial_cmp(&a.net_debate_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.unanswered_attack_count.cmp(&b.unanswered_attack_count))
        });

        let winning_debater_id = scorecards[0].agent_id.clone();
        let winning_claim_id = scorecards[0].root_claim_id.clone();
        let winner_score = scorecards[0].net_debate_score;

        let verdict_message = if let Some(ref judge_id) = self.config.judge_agent_id {
            let judge = self.roster.require(judge_id)?;
            let judge_prompt = build_judge_summary_prompt(topic, &scorecards, &tree, &tree_evaluation);
            let judge_out = judge
                .execute_turn(SwarmTurnInput {
                    turn_index: transcript.len(),
                    instruction: Message::user_text(judge_prompt),
                    visible_history: Vec::new(),
                    context,
                    upstream_outputs: BTreeMap::new(),
                })
                .await?;
            total_usage.accumulate(judge_out.usage);
            judge_out.message
        } else {
            let claim_stmt = tree
                .get_node(&winning_claim_id)
                .map_or("", |n| n.statement.as_str());
            Message::agent_text(format!(
                "[Debate Winner: `{winning_debater_id}` | score={winner_score:.3}]\n{claim_stmt}"
            ))
        };

        let tail_speeches: Vec<&str> = transcript
            .iter()
            .rev()
            .take(self.seats.len())
            .map(|t| t.speech.as_str())
            .collect();
        let final_sim = mean_pairwise_text_similarity(&tail_speeches);

        Ok(DebateVerdictReport {
            topic: topic.to_owned(),
            winning_debater_id,
            winning_claim_id,
            verdict_message,
            argument_tree: tree,
            tree_evaluation,
            scorecards,
            transcript,
            diagnostics: ConsensusDiagnostics {
                mean_pairwise_similarity: final_sim,
                shannon_entropy_bits: (1.0 - winner_score).max(0.0),
                agreement_certainty: winner_score,
                rounds_executed,
                early_stopped,
            },
            total_usage,
        })
    }
}

fn build_rebuttal_prompt(
    topic: &str,
    round: usize,
    seat: &DebaterSeat,
    tree: &ClaimRebuttalTree,
    unanswered_ids: &[String],
    opposing_roots: &[(&AgentId, &String)],
) -> String {
    let mut buf = format!(
        "[Debate Round {round} — Role: {}]\nMotion: {topic}\n",
        seat.stance.as_str()
    );
    if !unanswered_ids.is_empty() {
        buf.push_str("\nUnanswered Attacks Against Your Thesis (address with `REBUT: <id>`):\n");
        for aid in unanswered_ids {
            if let Some(n) = tree.get_node(aid) {
                buf.push_str(&format!("- `{}` (by `{}`): {}\n", n.node_id, n.author_agent, n.statement));
            }
        }
    }
    buf.push_str("\nOpposing Theses (challenge with `REBUT: <id>` or concede with `CONCEDE: <id>`):\n");
    for (opp_agent, opp_claim_id) in opposing_roots {
        if let Some(n) = tree.get_node(opp_claim_id) {
            buf.push_str(&format!("- `{opp_claim_id}` (by `{opp_agent}`): {}\n", n.statement));
        }
    }
    buf
}

fn resolve_rebuttal_directive(
    speech: &str,
    own_root: &str,
    unanswered_ids: &[String],
    opposing_roots: &[(&AgentId, &String)],
    tree: &ClaimRebuttalTree,
) -> (ArgumentNodeKind, String, bool) {
    for line in speech.lines() {
        let trimmed = line.trim();
        let upper = trimmed.to_ascii_uppercase();
        for (prefix, kind, is_concede) in [
            ("CONCEDE:", ArgumentNodeKind::Concession, true),
            ("UNDERCUT:", ArgumentNodeKind::Undercut, false),
            ("REBUT:", ArgumentNodeKind::Rebuttal, false),
            ("SUPPORT:", ArgumentNodeKind::SupportingEvidence, false),
        ] {
            if upper.starts_with(prefix) {
                let candidate_target = trimmed[prefix.len()..]
                    .split_whitespace()
                    .next()
                    .unwrap_or("")
                    .trim_matches(|c: char| matches!(c, '`' | ',' | ':' | ';'));
                if tree.get_node(candidate_target).is_some() {
                    return (kind, candidate_target.to_owned(), is_concede);
                }
            }
        }
    }

    // Default heuristic when no explicit tag was formatted:
    // counter the first unanswered attack against us if one exists, otherwise rebut the primary opponent's root claim.
    if let Some(first_attack) = unanswered_ids.first() {
        return (ArgumentNodeKind::Rebuttal, first_attack.clone(), false);
    }
    if let Some((_, opp_root)) = opposing_roots.first() {
        return (ArgumentNodeKind::Rebuttal, (*opp_root).clone(), false);
    }
    (ArgumentNodeKind::SupportingEvidence, own_root.to_owned(), false)
}

fn build_judge_summary_prompt(
    topic: &str,
    scorecards: &[DebaterScorecard],
    tree: &ClaimRebuttalTree,
    eval: &ArgumentEvaluation,
) -> String {
    let mut out = format!("Adjudicate debate on: {topic}\nArgumentation Scorecards:\n");
    for sc in scorecards {
        let label = eval
            .grounded_labels
            .get(&sc.root_claim_id)
            .map(|l| format!("{l:?}"))
            .unwrap_or_else(|| "Undecided".to_owned());
        let stmt = tree
            .get_node(&sc.root_claim_id)
            .map_or("", |n| n.statement.as_str());
        out.push_str(&format!(
            "- `{}` (claim=`{}`, grounded={label}, posterior={:.3}, unanswered={}, net={:.3}): {stmt}\n",
            sc.agent_id,
            sc.root_claim_id,
            sc.raw_posterior_strength,
            sc.unanswered_attack_count,
            sc.net_debate_score
        ));
    }
    out
}
