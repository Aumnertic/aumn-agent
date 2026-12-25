//! Mixture-of-Agents (`MoaEngine`) — Multi-Layer Proposer -> Critic -> Residual Pruning ->
//! Aggregator/Synthesizer Pipeline with Inter-Layer Agreement Early Stopping.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::a2a_swarm::consensus::{
    CandidateProposal, ConsensusDiagnostics, ProposalCritique, mean_pairwise_text_similarity,
};
use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::message::Message;
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{AgentId, AgentRoster, SwarmTurnInput, TokenUsageDelta};

/// Configuration for a single intermediate proposer/critic layer in [`MoaEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoaLayerSpec {
    /// Human-readable layer label (e.g., `"layer-0-divergent"`, `"layer-1-refinement"`).
    pub label: String,
    /// Proposer agent IDs dispatched concurrently in this layer.
    pub proposer_ids: Vec<AgentId>,
    /// Optional critic agent IDs that evaluate and re-score proposals before pruning.
    pub critic_ids: Vec<AgentId>,
    /// Maximum number of top-ranked proposals forwarded to the next layer (`0` = forward all).
    pub retain_top_k: usize,
    /// Number of highest-scoring proposals from the *previous* layer preserved via residual skip
    /// connection so refinement never regresses below an earlier strong draft.
    pub residual_carryover_k: usize,
}

impl MoaLayerSpec {
    /// Creates a new proposer layer retaining all drafts by default.
    pub fn new<I, S>(label: impl Into<String>, proposer_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            label: label.into(),
            proposer_ids: proposer_ids.into_iter().map(Into::into).collect(),
            critic_ids: Vec::new(),
            retain_top_k: 0,
            residual_carryover_k: 0,
        }
    }

    /// Attaches critic agents that score and annotate proposals produced by this layer.
    pub fn with_critics<I, S>(mut self, critic_ids: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.critic_ids = critic_ids.into_iter().map(Into::into).collect();
        self
    }

    /// Prunes proposals down to `retain_top_k` and carries forward `residual_carryover_k` top
    /// drafts from the preceding layer.
    pub fn with_pruning(mut self, retain_top_k: usize, residual_carryover_k: usize) -> Self {
        self.retain_top_k = retain_top_k;
        self.residual_carryover_k = residual_carryover_k;
        self
    }
}

/// Global orchestration and early-exit settings for [`MoaEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoaConfig {
    /// Final synthesizer / aggregator agent ID combining the last layer's surviving proposals.
    pub synthesizer_id: AgentId,
    /// If mean pairwise similarity among surviving proposals in a layer reaches this threshold
    /// (e.g., `0.92`), skip remaining intermediate layers and jump directly to synthesis.
    pub early_exit_agreement_threshold: f64,
    /// Minimum score threshold `[0.0, 1.0]` below which proposals are dropped (unless doing so
    /// would empty the layer).
    pub min_proposal_score: f64,
}

impl MoaConfig {
    /// Creates a default [`MoaConfig`] with `early_exit_agreement_threshold = 0.93`.
    pub fn new(synthesizer_id: impl Into<String>) -> Self {
        Self {
            synthesizer_id: synthesizer_id.into(),
            early_exit_agreement_threshold: 0.93,
            min_proposal_score: 0.25,
        }
    }
}

/// Telemetry snapshot recorded for each executed layer of [`MoaEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoaLayerTrace {
    /// Zero-based layer index.
    pub layer_index: usize,
    /// Layer label.
    pub label: String,
    /// Raw proposals produced by proposers in this layer.
    pub raw_proposals: Vec<CandidateProposal>,
    /// Structured critiques emitted by layer critics.
    pub critiques: Vec<ProposalCritique>,
    /// Proposals surviving critic re-scoring, threshold filtering, top-k pruning, and residual merge.
    pub surviving_proposals: Vec<CandidateProposal>,
    /// Mean pairwise similarity among `surviving_proposals`.
    pub layer_agreement: f64,
}

/// Final synthesized output and full layer-by-layer trace from [`MoaEngine::run`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MoaExecutionReport {
    /// Original task prompt.
    pub prompt: String,
    /// Final synthesized message produced by the aggregator agent.
    pub synthesized_message: Message,
    /// Per-layer proposal, critique, pruning, and agreement traces.
    pub layers: Vec<MoaLayerTrace>,
    /// Convergence and agreement summary.
    pub diagnostics: ConsensusDiagnostics,
    /// Total token, latency, and cost usage across all proposers, critics, and synthesizer.
    pub total_usage: TokenUsageDelta,
}

/// Multi-layer Mixture-of-Agents (MoA) proposer-critic-synthesizer runtime.
pub struct MoaEngine {
    roster: AgentRoster,
    layers: Vec<MoaLayerSpec>,
    config: MoaConfig,
}

impl MoaEngine {
    /// Creates a new [`MoaEngine`] validating that all referenced proposers, critics, and the
    /// synthesizer exist in `roster`.
    pub fn new(
        roster: AgentRoster,
        layers: Vec<MoaLayerSpec>,
        config: MoaConfig,
    ) -> A2aResult<Self> {
        if layers.is_empty() {
            return Err(A2aError::Consensus(
                "MoaEngine requires at least one proposer layer".to_owned(),
            ));
        }
        let _ = roster.require(&config.synthesizer_id)?;
        for (idx, layer) in layers.iter().enumerate() {
            if layer.proposer_ids.is_empty() {
                return Err(A2aError::Consensus(format!(
                    "MoA layer {idx} (`{}`) has zero proposers",
                    layer.label
                )));
            }
            for pid in &layer.proposer_ids {
                let _ = roster.require(pid)?;
            }
            for cid in &layer.critic_ids {
                let _ = roster.require(cid)?;
            }
        }
        Ok(Self {
            roster,
            layers,
            config,
        })
    }

    /// Executes the layered proposer -> critic -> pruning -> residual pipeline and runs final synthesis.
    pub async fn run(
        &self,
        prompt: &str,
        context: ContextVariables,
    ) -> A2aResult<MoaExecutionReport> {
        let mut active_references: Vec<CandidateProposal> = Vec::new();
        let mut active_critiques: Vec<ProposalCritique> = Vec::new();
        let mut layer_traces = Vec::new();
        let mut total_usage = TokenUsageDelta::default();
        let mut early_stopped = false;

        for (layer_idx, spec) in self.layers.iter().enumerate() {
            let proposer_prompt =
                build_layer_proposer_prompt(prompt, layer_idx, &active_references, &active_critiques);

            let mut join_set = JoinSet::new();
            for (slot_idx, proposer_id) in spec.proposer_ids.iter().enumerate() {
                let agent = self.roster.require(proposer_id)?;
                let p_text = proposer_prompt.clone();
                let ctx_clone = context.clone();
                let pid_clone = proposer_id.clone();
                join_set.spawn(async move {
                    let out = agent
                        .execute_turn(SwarmTurnInput {
                            turn_index: layer_idx,
                            instruction: Message::user_text(p_text),
                            visible_history: Vec::new(),
                            context: ctx_clone,
                            upstream_outputs: BTreeMap::new(),
                        })
                        .await?;
                    Ok::<_, A2aError>((slot_idx, pid_clone, out))
                });
            }

            let mut ordered_raw = Vec::with_capacity(spec.proposer_ids.len());
            while let Some(joined) = join_set.join_next().await {
                let item = joined.map_err(|err| {
                    A2aError::Consensus(format!("MoA proposer task aborted: {err}"))
                })??;
                ordered_raw.push(item);
            }
            ordered_raw.sort_by_key(|(slot_idx, _, _)| *slot_idx);

            let mut raw_proposals = Vec::with_capacity(ordered_raw.len());
            for (slot_idx, pid, out) in ordered_raw {
                total_usage.accumulate(out.usage);
                let mut prop = CandidateProposal::new(
                    format!("L{layer_idx}-{slot_idx}-{pid}"),
                    pid,
                    layer_idx,
                    out.message.combined_text(),
                    out.confidence,
                );
                prop.usage = out.usage;
                raw_proposals.push(prop);
            }

            // Optional Critic pass re-scoring proposals and generating revision guidance.
            let mut layer_critiques = Vec::new();
            if !spec.critic_ids.is_empty() {
                for prop in &mut raw_proposals {
                    let mut critic_scores = Vec::with_capacity(spec.critic_ids.len());
                    for cid in &spec.critic_ids {
                        let critic = self.roster.require(cid)?;
                        let crit_prompt = format!(
                            "Critique candidate `{}` for task `{prompt}`:\n---\n{}\n---\nIdentify flaws and assign confidence.",
                            prop.proposal_id, prop.content
                        );
                        let crit_out = critic
                            .execute_turn(SwarmTurnInput {
                                turn_index: layer_idx,
                                instruction: Message::user_text(crit_prompt),
                                visible_history: Vec::new(),
                                context: context.clone(),
                                upstream_outputs: BTreeMap::new(),
                            })
                            .await?;
                        total_usage.accumulate(crit_out.usage);
                        let review_text = crit_out.message.combined_text();
                        let parsed = parse_critique_feedback(
                            &prop.proposal_id,
                            cid,
                            &review_text,
                            crit_out.confidence,
                        );
                        critic_scores.push(parsed.quality_score);
                        layer_critiques.push(parsed);
                    }
                    if !critic_scores.is_empty() {
                        let mean_critic =
                            critic_scores.iter().sum::<f64>() / critic_scores.len() as f64;
                        prop.score = (0.35 * prop.score + 0.65 * mean_critic).clamp(0.0, 1.0);
                    }
                }
            }

            let mut candidates = raw_proposals.clone();
            if spec.residual_carryover_k > 0 && !active_references.is_empty() {
                let mut prev_sorted = active_references.clone();
                prev_sorted.sort_by(|a, b| {
                    b.score
                        .partial_cmp(&a.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                });
                for carry in prev_sorted.into_iter().take(spec.residual_carryover_k) {
                    candidates.push(carry);
                }
            }

            candidates.sort_by(|a, b| {
                b.score
                    .partial_cmp(&a.score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });

            let above_floor: Vec<CandidateProposal> = candidates
                .iter()
                .filter(|p| p.score >= self.config.min_proposal_score)
                .cloned()
                .collect();
            let mut surviving = if above_floor.is_empty() {
                vec![candidates[0].clone()]
            } else {
                above_floor
            };

            if spec.retain_top_k > 0 && surviving.len() > spec.retain_top_k {
                surviving.truncate(spec.retain_top_k);
            }

            let refs: Vec<&str> = surviving.iter().map(|p| p.content.as_str()).collect();
            let layer_agreement = mean_pairwise_text_similarity(&refs);

            layer_traces.push(MoaLayerTrace {
                layer_index: layer_idx,
                label: spec.label.clone(),
                raw_proposals,
                critiques: layer_critiques.clone(),
                surviving_proposals: surviving.clone(),
                layer_agreement,
            });

            active_references = surviving;
            active_critiques = layer_critiques;

            if layer_idx + 1 < self.layers.len()
                && active_references.len() >= 2
                && layer_agreement >= self.config.early_exit_agreement_threshold
            {
                early_stopped = true;
                break;
            }
        }

        let synthesizer = self.roster.require(&self.config.synthesizer_id)?;
        let synth_prompt =
            build_synthesizer_prompt(prompt, &active_references, &active_critiques);
        let synth_out = synthesizer
            .execute_turn(SwarmTurnInput {
                turn_index: layer_traces.len(),
                instruction: Message::user_text(synth_prompt),
                visible_history: Vec::new(),
                context,
                upstream_outputs: BTreeMap::new(),
            })
            .await?;
        total_usage.accumulate(synth_out.usage);

        let final_agreement = layer_traces
            .last()
            .map_or(1.0, |t| t.layer_agreement);
        let diagnostics = ConsensusDiagnostics {
            mean_pairwise_similarity: final_agreement,
            shannon_entropy_bits: (1.0 - final_agreement).max(0.0),
            agreement_certainty: final_agreement,
            rounds_executed: layer_traces.len(),
            early_stopped,
        };

        Ok(MoaExecutionReport {
            prompt: prompt.to_owned(),
            synthesized_message: synth_out.message,
            layers: layer_traces,
            diagnostics,
            total_usage,
        })
    }
}

fn build_layer_proposer_prompt(
    task_prompt: &str,
    layer_idx: usize,
    references: &[CandidateProposal],
    critiques: &[ProposalCritique],
) -> String {
    if references.is_empty() {
        return task_prompt.to_owned();
    }
    let mut buf = format!(
        "Original Task:\n{task_prompt}\n\nReference Drafts from Layer {} (synthesize strengths and fix flaws):\n",
        layer_idx.saturating_sub(1)
    );
    for (i, prop) in references.iter().enumerate() {
        buf.push_str(&format!(
            "\n[Draft {} by `{}` | score={:.2}]:\n{}\n",
            i + 1,
            prop.author_agent,
            prop.score,
            prop.content
        ));
        for crit in critiques
            .iter()
            .filter(|c| c.target_proposal_id == prop.proposal_id)
        {
            if !crit.identified_flaws.is_empty() {
                buf.push_str(&format!(
                    "  - Critic `{}` flaws: {}\n",
                    crit.critic_agent,
                    crit.identified_flaws.join("; ")
                ));
            }
        }
    }
    buf
}

fn build_synthesizer_prompt(
    task_prompt: &str,
    surviving: &[CandidateProposal],
    critiques: &[ProposalCritique],
) -> String {
    let mut buf = format!(
        "Synthesize the definitive, highest-accuracy final response for:\n{task_prompt}\n\nTop Verified Candidate Proposals:\n"
    );
    for prop in surviving {
        buf.push_str(&format!(
            "- [{} | author={} | score={:.2}]: {}\n",
            prop.proposal_id, prop.author_agent, prop.score, prop.content
        ));
    }
    if !critiques.is_empty() {
        buf.push_str("\nCritic Guidance:\n");
        for crit in critiques {
            buf.push_str(&format!(
                "- On `{}` ({:.2}): {}\n",
                crit.target_proposal_id, crit.quality_score, crit.revision_guidance
            ));
        }
    }
    buf
}

fn parse_critique_feedback(
    target_id: &str,
    critic_id: &str,
    text: &str,
    fallback_confidence: f64,
) -> ProposalCritique {
    let mut flaws = Vec::new();
    let mut explicit_score: Option<f64> = None;

    for line in text.lines() {
        let trimmed = line.trim();
        let lower = trimmed.to_ascii_lowercase();
        if let Some(rest) = lower.strip_prefix("score:")
            && let Ok(val) = rest.trim().parse::<f64>()
        {
            explicit_score = Some(if val > 1.0 { val / 10.0 } else { val });
        } else if lower.starts_with("flaw:") || lower.starts_with("- flaw:") {
            if let Some((_, detail)) = trimmed.split_once(':') {
                let d = detail.trim();
                if !d.is_empty() {
                    flaws.push(d.to_owned());
                }
            }
        }
    }

    let penalty = (flaws.len() as f64 * 0.15).min(0.6);
    let score = explicit_score
        .unwrap_or_else(|| (fallback_confidence - penalty).max(0.1))
        .clamp(0.0, 1.0);

    ProposalCritique {
        target_proposal_id: target_id.to_owned(),
        critic_agent: critic_id.to_owned(),
        quality_score: score,
        identified_flaws: flaws,
        revision_guidance: text.trim().to_owned(),
    }
}
