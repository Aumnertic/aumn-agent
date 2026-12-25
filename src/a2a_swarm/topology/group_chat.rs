//! AutoGen-Inspired Multi-Party `GroupChatManager` Supporting Round-Robin, Smooth Weighted
//! Priority, Capability-Affinity, `@mention` Routing, Dynamic Selector Callbacks, and Finite-State
//! Speaker Transition Graphs.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::message::{Artifact, Message};
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{
    AgentId, AgentRoster, ExecutionStepTrace, SwarmTurnAction, SwarmTurnInput, TokenUsageDelta,
};

/// Single attributed utterance in a multi-agent group chat transcript.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupChatUtterance {
    /// Zero-based turn number.
    pub turn_index: usize,
    /// Speaking agent ID (`"user"` for the initial seed prompt).
    pub speaker_id: String,
    /// Message content emitted in this turn.
    pub message: Message,
    /// Self-reported speaker confidence.
    pub confidence: f64,
}

/// Custom synchronous speaker-selection callback signature.
pub type SpeakerSelectorFn = dyn Fn(&[GroupChatUtterance], &ContextVariables, &[AgentId]) -> Option<AgentId>
    + Send
    + Sync
    + 'static;

/// Policy governing how the next speaker is chosen at each turn of a [`GroupChatManager`] session.
#[derive(Clone)]
pub enum SpeakerSelectionStrategy {
    /// Deterministic cyclic rotation across `ordered_speakers`.
    RoundRobin {
        /// Explicit speaker ring order (defaults to sorted roster order if empty).
        ordered_speakers: Vec<AgentId>,
    },
    /// Smooth weighted round-robin (Nginx-style effective weight scheduling) ensuring proportional
    /// air-time without consecutive monologues.
    PriorityWeighted {
        /// Map of `agent_id -> positive weight`.
        weights: BTreeMap<AgentId, i64>,
    },
    /// Dynamically picks the speaker whose advertised `AgentSkill` tags and role keywords best
    /// match the latest utterance, applying a recency cooldown penalty to avoid immediate repeats.
    CapabilityAffinity {
        /// Whether `@agent_id` mentions in the latest utterance override tag scoring.
        honor_mentions: bool,
        /// Score penalty subtracted from the agent who spoke on the immediately preceding turn.
        repeat_speaker_penalty: i64,
    },
    /// Enforces a directed speaker transition graph (`current_speaker -> allowed_next_speakers`),
    /// selecting among legal successors via `@mention` or skill affinity.
    TransitionGraph {
        /// Adjacency list of permitted `speaker -> [next_speakers]` edges.
        allowed_transitions: HashMap<AgentId, Vec<AgentId>>,
        /// Whether `allowed_transitions` denotes a `Disallow` list (`false`) or strict `Allow` list (`true`).
        is_allow_list: bool,
    },
    /// Caller-supplied custom selector closure.
    DynamicCallback(Arc<SpeakerSelectorFn>),
}

impl std::fmt::Debug for SpeakerSelectionStrategy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RoundRobin { ordered_speakers } => f
                .debug_struct("RoundRobin")
                .field("ordered_speakers", ordered_speakers)
                .finish(),
            Self::PriorityWeighted { weights } => f
                .debug_struct("PriorityWeighted")
                .field("weights", weights)
                .finish(),
            Self::CapabilityAffinity {
                honor_mentions,
                repeat_speaker_penalty,
            } => f
                .debug_struct("CapabilityAffinity")
                .field("honor_mentions", honor_mentions)
                .field("repeat_speaker_penalty", repeat_speaker_penalty)
                .finish(),
            Self::TransitionGraph {
                allowed_transitions,
                is_allow_list,
            } => f
                .debug_struct("TransitionGraph")
                .field("allowed_transitions", allowed_transitions)
                .field("is_allow_list", is_allow_list)
                .finish(),
            Self::DynamicCallback(_) => f.write_str("DynamicCallback(<fn>)"),
        }
    }
}

/// Moderation and termination parameters for [`GroupChatManager`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupChatConfig {
    /// Hard cap on conversational turns.
    pub max_rounds: usize,
    /// Sliding window size of recent messages exposed to each speaker (`0` = full history).
    pub visible_window_turns: usize,
    /// Case-insensitive phrases that conclude the group chat when emitted by a speaker
    /// (e.g., `"TERMINATE"`, `"[CONSENSUS_REACHED]"`).
    pub termination_phrases: Vec<String>,
    /// Whether an explicit `SwarmTurnAction::Handoff` emitted inside group chat overrides
    /// the next speaker selection for one turn.
    pub allow_explicit_handoff: bool,
}

impl Default for GroupChatConfig {
    fn default() -> Self {
        Self {
            max_rounds: 12,
            visible_window_turns: 16,
            termination_phrases: vec!["TERMINATE".to_owned(), "[RESOLVED]".to_owned()],
            allow_explicit_handoff: true,
        }
    }
}

/// Reason why a [`GroupChatManager`] session concluded.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroupChatStopReason {
    /// Agent returned `SwarmTurnAction::Terminate`.
    ExplicitTerminateAction(String),
    /// Utterance contained a configured termination phrase.
    TerminationPhraseMatched(String),
    /// Reached `config.max_rounds`.
    MaxRoundsReached,
    /// Transition policy yielded zero eligible next speakers.
    NoEligibleSpeaker,
}

/// Complete session transcript and telemetry returned by [`GroupChatManager::run_session`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroupChatReport {
    /// Chronological attributed utterances (index 0 is the seed topic).
    pub transcript: Vec<GroupChatUtterance>,
    /// Final utterance message emitted before termination.
    pub final_message: Message,
    /// Why the session stopped.
    pub stop_reason: GroupChatStopReason,
    /// Per-agent turn counts for participation balance auditing.
    pub speaker_turn_counts: BTreeMap<AgentId, usize>,
    /// Merged context variables across all turns.
    pub context: ContextVariables,
    /// Artifacts produced during the discussion.
    pub artifacts: Vec<Artifact>,
    /// Step execution traces.
    pub traces: Vec<ExecutionStepTrace>,
    /// Total token, latency, and cost usage.
    pub total_usage: TokenUsageDelta,
}

/// Multi-agent moderated group chat runtime.
pub struct GroupChatManager {
    roster: AgentRoster,
    strategy: SpeakerSelectionStrategy,
    config: GroupChatConfig,
}

impl GroupChatManager {
    /// Constructs a new [`GroupChatManager`].
    pub fn new(
        roster: AgentRoster,
        strategy: SpeakerSelectionStrategy,
        config: GroupChatConfig,
    ) -> Self {
        Self {
            roster,
            strategy,
            config,
        }
    }

    /// Runs a moderated multi-party discussion seeded with `initial_topic` until a termination
    /// trigger fires or `max_rounds` is reached.
    pub async fn run_session(
        &self,
        initial_topic: Message,
        mut context: ContextVariables,
    ) -> A2aResult<GroupChatReport> {
        if self.roster.is_empty() {
            return Err(A2aError::Orchestration(
                "cannot run GroupChatManager with an empty roster".to_owned(),
            ));
        }

        let all_ids = self.roster.agent_ids();
        let mut current_weights: BTreeMap<AgentId, i64> = all_ids
            .iter()
            .map(|id| (id.clone(), 0_i64))
            .collect();

        let mut transcript = vec![GroupChatUtterance {
            turn_index: 0,
            speaker_id: "user".to_owned(),
            message: initial_topic.clone(),
            confidence: 1.0,
        }];
        let mut speaker_turn_counts: BTreeMap<AgentId, usize> = BTreeMap::new();
        let mut artifacts = Vec::new();
        let mut traces = Vec::new();
        let mut total_usage = TokenUsageDelta::default();
        let mut forced_next: Option<AgentId> = None;
        let mut rr_cursor = 0_usize;
        let mut last_message = initial_topic;

        for round in 0..self.config.max_rounds {
            let next_speaker_id = if let Some(forced) = forced_next.take() {
                if self.roster.get(&forced).is_some() {
                    Some(forced)
                } else {
                    self.pick_next_speaker(
                        &transcript,
                        &context,
                        &all_ids,
                        &mut rr_cursor,
                        &mut current_weights,
                    )
                }
            } else {
                self.pick_next_speaker(
                    &transcript,
                    &context,
                    &all_ids,
                    &mut rr_cursor,
                    &mut current_weights,
                )
            };

            let Some(speaker_id) = next_speaker_id else {
                return Ok(GroupChatReport {
                    transcript,
                    final_message: last_message,
                    stop_reason: GroupChatStopReason::NoEligibleSpeaker,
                    speaker_turn_counts,
                    context,
                    artifacts,
                    traces,
                    total_usage,
                });
            };

            let speaker = self.roster.require(&speaker_id)?;
            let visible_history = self.build_visible_history(&transcript);
            let latest_prompt = transcript
                .last()
                .map(|u| {
                    Message::user_text(format!(
                        "[{}]: {}",
                        u.speaker_id,
                        u.message.combined_text()
                    ))
                })
                .unwrap_or_else(|| last_message.clone());

            let out = speaker
                .execute_turn(SwarmTurnInput {
                    turn_index: round,
                    instruction: latest_prompt,
                    visible_history,
                    context: context.clone(),
                    upstream_outputs: BTreeMap::new(),
                })
                .await?;

            total_usage.accumulate(out.usage);
            context.merge_from(&out.context_updates);
            artifacts.extend(out.artifacts.clone());
            *speaker_turn_counts.entry(speaker_id.clone()).or_insert(0) += 1;
            traces.push(ExecutionStepTrace::from_output(
                round,
                "group_chat",
                &out,
            ));

            let combined = out.message.combined_text();
            last_message = out.message.clone();
            transcript.push(GroupChatUtterance {
                turn_index: round + 1,
                speaker_id: speaker_id.clone(),
                message: out.message,
                confidence: out.confidence,
            });

            match out.action {
                SwarmTurnAction::Terminate { reason } => {
                    return Ok(GroupChatReport {
                        transcript,
                        final_message: last_message,
                        stop_reason: GroupChatStopReason::ExplicitTerminateAction(reason),
                        speaker_turn_counts,
                        context,
                        artifacts,
                        traces,
                        total_usage,
                    });
                }
                SwarmTurnAction::Handoff { target_agent, .. }
                    if self.config.allow_explicit_handoff =>
                {
                    forced_next = Some(target_agent);
                }
                _ => {}
            }

            if let Some(matched_phrase) = self.find_termination_phrase(&combined) {
                return Ok(GroupChatReport {
                    transcript,
                    final_message: last_message,
                    stop_reason: GroupChatStopReason::TerminationPhraseMatched(matched_phrase),
                    speaker_turn_counts,
                    context,
                    artifacts,
                    traces,
                    total_usage,
                });
            }
        }

        Ok(GroupChatReport {
            transcript,
            final_message: last_message,
            stop_reason: GroupChatStopReason::MaxRoundsReached,
            speaker_turn_counts,
            context,
            artifacts,
            traces,
            total_usage,
        })
    }

    fn pick_next_speaker(
        &self,
        transcript: &[GroupChatUtterance],
        context: &ContextVariables,
        all_ids: &[AgentId],
        rr_cursor: &mut usize,
        current_weights: &mut BTreeMap<AgentId, i64>,
    ) -> Option<AgentId> {
        let prev_speaker = transcript
            .last()
            .map(|u| u.speaker_id.as_str())
            .filter(|id| *id != "user");
        let latest_text = transcript
            .last()
            .map(|u| u.message.combined_text())
            .unwrap_or_default();

        match &self.strategy {
            SpeakerSelectionStrategy::RoundRobin { ordered_speakers } => {
                let ring: Vec<&AgentId> = if ordered_speakers.is_empty() {
                    all_ids.iter().collect()
                } else {
                    ordered_speakers
                        .iter()
                        .filter(|id| self.roster.get(id).is_some())
                        .collect()
                };
                if ring.is_empty() {
                    return None;
                }
                let idx = *rr_cursor % ring.len();
                *rr_cursor = rr_cursor.wrapping_add(1);
                Some(ring[idx].clone())
            }
            SpeakerSelectionStrategy::PriorityWeighted { weights } => {
                smooth_weighted_select(all_ids, weights, current_weights)
            }
            SpeakerSelectionStrategy::CapabilityAffinity {
                honor_mentions,
                repeat_speaker_penalty,
            } => {
                if *honor_mentions
                    && let Some(mentioned) = extract_mentioned_agent(&latest_text, all_ids, prev_speaker)
                {
                    return Some(mentioned);
                }
                self.score_best_affinity(all_ids, &latest_text, prev_speaker, *repeat_speaker_penalty)
            }
            SpeakerSelectionStrategy::TransitionGraph {
                allowed_transitions,
                is_allow_list,
            } => {
                let eligible: Vec<AgentId> = match prev_speaker {
                    None => all_ids.to_vec(),
                    Some(prev) => {
                        let listed = allowed_transitions.get(prev);
                        all_ids
                            .iter()
                            .filter(|cand| {
                                let in_list =
                                    listed.is_some_and(|vec| vec.iter().any(|x| x == *cand));
                                if *is_allow_list { in_list } else { !in_list }
                            })
                            .cloned()
                            .collect()
                    }
                };
                if eligible.is_empty() {
                    return None;
                }
                if let Some(mentioned) =
                    extract_mentioned_agent(&latest_text, &eligible, prev_speaker)
                {
                    return Some(mentioned);
                }
                self.score_best_affinity(&eligible, &latest_text, prev_speaker, 25)
            }
            SpeakerSelectionStrategy::DynamicCallback(cb) => cb(transcript, context, all_ids),
        }
    }

    fn score_best_affinity(
        &self,
        candidates: &[AgentId],
        latest_text: &str,
        prev_speaker: Option<&str>,
        repeat_penalty: i64,
    ) -> Option<AgentId> {
        let lower = latest_text.to_ascii_lowercase();
        let mut best: Option<(i64, AgentId)> = None;

        for cand_id in candidates {
            let Some(agent) = self.roster.get(cand_id) else {
                continue;
            };
            let mut score = 10_i64;
            for sk in agent.skills() {
                for tag in &sk.tags {
                    if lower.contains(&tag.to_ascii_lowercase()) {
                        score += 30;
                    }
                }
            }
            for word in agent.role_description().split_whitespace() {
                if word.len() >= 4 && lower.contains(&word.to_ascii_lowercase()) {
                    score += 10;
                }
            }
            if prev_speaker == Some(cand_id.as_str()) {
                score -= repeat_penalty;
            }
            if best.as_ref().is_none_or(|(b, _)| score > *b) {
                best = Some((score, cand_id.clone()));
            }
        }
        best.map(|(_, id)| id)
    }

    fn build_visible_history(&self, transcript: &[GroupChatUtterance]) -> Vec<Message> {
        let slice = if self.config.visible_window_turns == 0
            || transcript.len() <= self.config.visible_window_turns
        {
            transcript
        } else {
            &transcript[transcript.len() - self.config.visible_window_turns..]
        };
        slice
            .iter()
            .map(|u| {
                Message::user_text(format!(
                    "[{}]: {}",
                    u.speaker_id,
                    u.message.combined_text()
                ))
            })
            .collect()
    }

    fn find_termination_phrase(&self, text: &str) -> Option<String> {
        let upper = text.to_ascii_uppercase();
        self.config
            .termination_phrases
            .iter()
            .find(|p| !p.is_empty() && upper.contains(&p.to_ascii_uppercase()))
            .cloned()
    }
}

fn smooth_weighted_select(
    all_ids: &[AgentId],
    configured_weights: &BTreeMap<AgentId, i64>,
    current_weights: &mut BTreeMap<AgentId, i64>,
) -> Option<AgentId> {
    let mut total_weight = 0_i64;
    let mut best_id: Option<AgentId> = None;
    let mut best_current = i64::MIN;

    for id in all_ids {
        let eff = configured_weights.get(id).copied().unwrap_or(1).max(1);
        total_weight = total_weight.saturating_add(eff);
        let entry = current_weights.entry(id.clone()).or_insert(0);
        *entry = entry.saturating_add(eff);
        if *entry > best_current {
            best_current = *entry;
            best_id = Some(id.clone());
        }
    }

    if let Some(ref chosen) = best_id
        && let Some(cw) = current_weights.get_mut(chosen)
    {
        *cw = cw.saturating_sub(total_weight);
    }
    best_id
}

fn extract_mentioned_agent(
    text: &str,
    eligible: &[AgentId],
    prev_speaker: Option<&str>,
) -> Option<AgentId> {
    for cand in eligible {
        if Some(cand.as_str()) == prev_speaker {
            continue;
        }
        let mention = format!("@{cand}");
        if text.contains(&mention) {
            return Some(cand.clone());
        }
    }
    None
}
