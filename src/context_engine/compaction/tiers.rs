//! Multi-Tier Progressive Lossless History Compactor.
//!
//! Progressively reduces conversation token footprint without losing any facts or breaking
//! tool-call pairing:
//! - **Tier 0**: Hot protected tail spans + explicitly pinned turns (never touched).
//! - **Tier 1**: Micro-compaction of superseded file reads and stale command outputs.
//! - **Tier 2**: Episodic folding of older atomic spans into [`ArchivePointer`] blocks.
//! - **Tier 3**: Consolidated session checkpoint rollup into `session_summary` + recall manifest.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::context_engine::tokenizer::CalibratedTokenizer;
use crate::context_engine::types::{ContentPart, ContextMessage, ContextRole, ProviderFamily};
use crate::context_engine::Result;

use super::archive_vault::{ArchivePointer, ArchiveVault};
use super::micro_compact::{MicroCompactConfig, MicroCompactStats, MicroCompactor};
use super::prompt_synthesizer::{CompactionPromptBuilder, PromptSynthesizerConfig};
use super::state_extractor::{SessionStateExtractor, StructuredSessionState};
use super::tool_integrity::ToolIntegrityEnforcer;

/// Highest compaction stage executed during a compaction pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompactionTier {
    Tier0NoOp,
    Tier1MicroCompacted,
    Tier2EpisodicSpans,
    Tier3FullCheckpoint,
}

/// Policy tuning multi-tier compaction progression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompactionPolicy {
    /// Number of trailing atomic turn spans protected verbatim as the hot working tail.
    pub protected_tail_atomic_spans: usize,
    /// Number of older atomic spans grouped together into each Tier-2 episode archive.
    pub episode_chunk_spans: usize,
    /// Maximum inline episode blocks tolerated before promoting to a Tier-3 session checkpoint.
    pub tier3_rollup_episode_threshold: usize,
    /// Automatically heal orphaned/duplicate `tool_use` & `tool_result` pairs prior to compaction.
    pub auto_heal_tool_integrity: bool,
    pub micro_compact: MicroCompactConfig,
    pub prompt_synthesizer: PromptSynthesizerConfig,
}

impl Default for CompactionPolicy {
    fn default() -> Self {
        Self {
            protected_tail_atomic_spans: 3,
            episode_chunk_spans: 3,
            tier3_rollup_episode_threshold: 4,
            auto_heal_tool_integrity: true,
            micro_compact: MicroCompactConfig::default(),
            prompt_synthesizer: PromptSynthesizerConfig::default(),
        }
    }
}

/// Result returned by [`MultiTierCompactor::compact_to_target`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompactionOutcome {
    pub highest_tier_applied: CompactionTier,
    pub before_tokens: usize,
    pub after_tokens: usize,
    pub tokens_freed: usize,
    pub compacted_messages: Vec<ContextMessage>,
    pub updated_session_summary: Option<String>,
    pub session_state: StructuredSessionState,
    pub created_pointers: Vec<ArchivePointer>,
    pub micro_stats: MicroCompactStats,
    pub repair_actions_count: usize,
}

/// Progressive 4-tier lossless history compactor.
#[derive(Debug, Clone, Default)]
pub struct MultiTierCompactor {
    policy: CompactionPolicy,
    integrity: ToolIntegrityEnforcer,
    extractor: SessionStateExtractor,
    micro: MicroCompactor,
    synthesizer: CompactionPromptBuilder,
}

impl MultiTierCompactor {
    /// Constructs a [`MultiTierCompactor`] from `policy`.
    pub fn new(policy: CompactionPolicy) -> Self {
        let micro = MicroCompactor::new(policy.micro_compact.clone());
        let synthesizer = CompactionPromptBuilder::new(policy.prompt_synthesizer.clone());
        Self {
            policy,
            integrity: ToolIntegrityEnforcer::new(),
            extractor: SessionStateExtractor::new(),
            micro,
            synthesizer,
        }
    }

    /// Compacts `messages` progressively through Tier 1 -> Tier 2 -> Tier 3 until at least
    /// `target_free_tokens` are reclaimed (or all eligible non-protected spans are folded).
    #[allow(clippy::too_many_arguments)]
    pub fn compact_to_target(
        &self,
        messages: &[ContextMessage],
        prior_state: Option<&StructuredSessionState>,
        prior_summary: Option<&str>,
        target_free_tokens: usize,
        vault: &mut ArchiveVault,
        tokenizer: &CalibratedTokenizer,
        provider: ProviderFamily,
        model_id: &str,
        now_unix_ms: u64,
    ) -> Result<CompactionOutcome> {
        let (mut working, repairs) = if self.policy.auto_heal_tool_integrity {
            self.integrity.repair(messages)
        } else {
            (messages.to_vec(), Vec::new())
        };
        let repair_actions_count = repairs.len();

        let session_state = self.extractor.extract(prior_state, &working);
        let before_tokens = estimate_slice_tokens(tokenizer, provider, model_id, &working);

        if target_free_tokens == 0 || working.is_empty() {
            return Ok(CompactionOutcome {
                highest_tier_applied: CompactionTier::Tier0NoOp,
                before_tokens,
                after_tokens: before_tokens,
                tokens_freed: 0,
                compacted_messages: working,
                updated_session_summary: prior_summary.map(str::to_owned),
                session_state,
                created_pointers: Vec::new(),
                micro_stats: MicroCompactStats::default(),
                repair_actions_count,
            });
        }

        // --- TIER 1: Micro-compaction over stale & superseded tool outputs ---
        let micro_stats = self.micro.compact_in_place(
            &mut working,
            vault,
            tokenizer,
            provider,
            model_id,
            now_unix_ms,
        )?;
        let after_t1 = estimate_slice_tokens(tokenizer, provider, model_id, &working);
        let freed_t1 = before_tokens.saturating_sub(after_t1);

        if freed_t1 >= target_free_tokens {
            return Ok(CompactionOutcome {
                highest_tier_applied: if freed_t1 > 0 {
                    CompactionTier::Tier1MicroCompacted
                } else {
                    CompactionTier::Tier0NoOp
                },
                before_tokens,
                after_tokens: after_t1,
                tokens_freed: freed_t1,
                compacted_messages: working,
                updated_session_summary: prior_summary.map(str::to_owned),
                session_state,
                created_pointers: Vec::new(),
                micro_stats,
                repair_actions_count,
            });
        }

        // --- TIER 2: Episodic folding of older atomic spans ---
        let spans = self.integrity.partition_atomic_spans(&working);
        if spans.len() <= self.policy.protected_tail_atomic_spans {
            return Ok(CompactionOutcome {
                highest_tier_applied: if freed_t1 > 0 {
                    CompactionTier::Tier1MicroCompacted
                } else {
                    CompactionTier::Tier0NoOp
                },
                before_tokens,
                after_tokens: after_t1,
                tokens_freed: freed_t1,
                compacted_messages: working,
                updated_session_summary: prior_summary.map(str::to_owned),
                session_state,
                created_pointers: Vec::new(),
                micro_stats,
                repair_actions_count,
            });
        }

        let fold_horizon = spans.len() - self.policy.protected_tail_atomic_spans;
        let chunk_size = self.policy.episode_chunk_spans.max(1);
        let mut created_pointers: Vec<ArchivePointer> = Vec::new();
        let mut rebuilt: Vec<ContextMessage> = Vec::new();
        let mut running_freed = freed_t1;

        let mut span_cursor = 0_usize;
        while span_cursor < fold_horizon {
            if spans[span_cursor].pinned || running_freed >= target_free_tokens {
                let sp = &spans[span_cursor];
                rebuilt.extend_from_slice(&working[sp.start_msg_index..=sp.end_msg_index]);
                span_cursor += 1;
                continue;
            }

            // Gather up to `chunk_size` contiguous unpinned spans prior to `fold_horizon`.
            let chunk_start_span = span_cursor;
            let mut chunk_end_span = span_cursor;
            while chunk_end_span + 1 < fold_horizon
                && (chunk_end_span - chunk_start_span + 1) < chunk_size
                && !spans[chunk_end_span + 1].pinned
            {
                chunk_end_span += 1;
            }

            let msg_lo = spans[chunk_start_span].start_msg_index;
            let msg_hi = spans[chunk_end_span].end_msg_index;
            let slice = &working[msg_lo..=msg_hi];

            // Skip re-archiving a 1-message slice that is already purely an ArchiveReference episode.
            let already_episode = slice.len() == 1
                && slice[0]
                    .parts
                    .iter()
                    .all(|p| matches!(p, ContentPart::ArchiveReference { .. }));
            if already_episode {
                rebuilt.extend_from_slice(slice);
                span_cursor = chunk_end_span + 1;
                continue;
            }

            let slice_tokens = estimate_slice_tokens(tokenizer, provider, model_id, slice);
            let brief_label = format!(
                "Episode turns {}..={} ({} messages)",
                spans[chunk_start_span].start_turn,
                spans[chunk_end_span].end_turn,
                slice.len()
            );
            let pointer =
                vault.archive_span(slice, slice_tokens, &brief_label, now_unix_ms)?;
            let digest = self.synthesizer.synthesize_deterministic_extractive(
                &session_state,
                slice,
                &pointer,
            );

            let episode_msg = ContextMessage {
                message_id: format!("msg_episode_{}", pointer.archive_id),
                turn_index: pointer.start_turn,
                role: ContextRole::User,
                parts: vec![
                    pointer.to_content_part(),
                    ContentPart::Text {
                        text: digest.final_markdown_xml,
                    },
                ],
                pinned: false,
                relevance_score: 0.72,
                created_unix_ms: now_unix_ms,
                cache_control: None,
                metadata: BTreeMap::new(),
            };
            let ep_tokens = tokenizer
                .estimate_message(provider, model_id, &episode_msg)
                .calibrated_tokens;
            running_freed += slice_tokens.saturating_sub(ep_tokens);
            created_pointers.push(pointer);
            rebuilt.push(episode_msg);

            span_cursor = chunk_end_span + 1;
        }

        // Append protected tail spans verbatim.
        for sp in &spans[fold_horizon..] {
            rebuilt.extend_from_slice(&working[sp.start_msg_index..=sp.end_msg_index]);
        }

        let after_t2 = estimate_slice_tokens(tokenizer, provider, model_id, &rebuilt);
        let freed_t2 = before_tokens.saturating_sub(after_t2);

        // Count inline episode messages to decide whether Tier-3 checkpoint rollup is warranted.
        let inline_episode_count = rebuilt
            .iter()
            .filter(|m| {
                m.parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::ArchiveReference { .. }))
            })
            .count();

        if freed_t2 >= target_free_tokens
            && inline_episode_count <= self.policy.tier3_rollup_episode_threshold
        {
            return Ok(CompactionOutcome {
                highest_tier_applied: if created_pointers.is_empty() {
                    CompactionTier::Tier1MicroCompacted
                } else {
                    CompactionTier::Tier2EpisodicSpans
                },
                before_tokens,
                after_tokens: after_t2,
                tokens_freed: freed_t2,
                compacted_messages: rebuilt,
                updated_session_summary: prior_summary.map(str::to_owned),
                session_state,
                created_pointers,
                micro_stats,
                repair_actions_count,
            });
        }

        // --- TIER 3: Full Session Checkpoint Rollup ---
        let (rolled_messages, checkpoint_summary) =
            self.rollup_tier3_checkpoint(&rebuilt, &session_state, prior_summary, &created_pointers);
        let family = crate::context_engine::tokenizer::TokenizerFamily::infer(provider, model_id);
        let summary_tokens = tokenizer
            .estimate_text_for_model(family, model_id, &checkpoint_summary)
            .calibrated_tokens;
        let msg_tokens = estimate_slice_tokens(tokenizer, provider, model_id, &rolled_messages);
        let after_t3 = msg_tokens + summary_tokens;
        let freed_t3 = before_tokens.saturating_sub(after_t3);

        Ok(CompactionOutcome {
            highest_tier_applied: CompactionTier::Tier3FullCheckpoint,
            before_tokens,
            after_tokens: after_t3,
            tokens_freed: freed_t3,
            compacted_messages: rolled_messages,
            updated_session_summary: Some(checkpoint_summary),
            session_state,
            created_pointers,
            micro_stats,
            repair_actions_count,
        })
    }

    fn rollup_tier3_checkpoint(
        &self,
        tier2_messages: &[ContextMessage],
        state: &StructuredSessionState,
        prior_summary: Option<&str>,
        new_pointers: &[ArchivePointer],
    ) -> (Vec<ContextMessage>, String) {
        let mut collected_archive_refs = Vec::new();
        let mut retained_messages = Vec::new();

        for msg in tier2_messages {
            let is_pure_episode = msg.message_id.starts_with("msg_episode_")
                || msg
                    .parts
                    .iter()
                    .any(|p| matches!(p, ContentPart::ArchiveReference { .. }));
            if is_pure_episode && !msg.pinned {
                for part in &msg.parts {
                    if let ContentPart::ArchiveReference {
                        archive_id,
                        start_turn,
                        end_turn,
                        original_tokens,
                        summary,
                        touched_files,
                    } = part
                    {
                        collected_archive_refs.push(format!(
                            "  - `{archive_id}` (turns {start_turn}..={end_turn}, {original_tokens} tok, files=[{}]): {summary}",
                            touched_files.join(", ")
                        ));
                    }
                }
            } else {
                retained_messages.push(msg.clone());
            }
        }

        let mut raw_checkpoint = String::with_capacity(3072);
        raw_checkpoint.push_str(&state.render_xml_ledger());
        if let Some(prev) = prior_summary {
            let trimmed = prev.trim();
            if !trimmed.is_empty() {
                raw_checkpoint.push_str("\n<prior_checkpoint_notes>\n");
                raw_checkpoint.push_str(&crate::context_engine::artifact_outline::truncate_utf8_chars(
                    trimmed, 1200,
                ));
                raw_checkpoint.push_str("\n</prior_checkpoint_notes>");
            }
        }
        if !collected_archive_refs.is_empty() {
            raw_checkpoint.push_str("\n<archive_recall_manifest>\n");
            for line in &collected_archive_refs {
                raw_checkpoint.push_str(line);
                raw_checkpoint.push('\n');
            }
            raw_checkpoint.push_str("</archive_recall_manifest>");
        }

        let guarded =
            self.synthesizer
                .validate_and_enforce_guardrails(&raw_checkpoint, state, new_pointers);

        (retained_messages, guarded.final_markdown_xml)
    }
}

fn estimate_slice_tokens(
    tokenizer: &CalibratedTokenizer,
    provider: ProviderFamily,
    model_id: &str,
    messages: &[ContextMessage],
) -> usize {
    messages
        .iter()
        .map(|m| tokenizer.estimate_message(provider, model_id, m).calibrated_tokens)
        .sum()
}
