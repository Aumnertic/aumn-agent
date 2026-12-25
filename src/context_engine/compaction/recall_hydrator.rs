//! Token-Budgeted Hybrid On-Demand Archive Recall Hydrator.
//!
//! Enables an agent or tool router to recall compacted historical details on demand via
//! direct `archive_id` expansion, file-path lookup, turn-range lookup, or hybrid Reciprocal
//! Rank Fusion (RRF) combining Okapi BM25 lexical relevance with file-path and recency signals,
//! strictly bounded by `max_token_budget` so recalled context never overflows the active turn.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::context_engine::artifact_outline::truncate_utf8_chars;
use crate::context_engine::tokenizer::CalibratedTokenizer;
use crate::context_engine::types::{ContextMessage, ProviderFamily};
use crate::context_engine::Result;

use super::archive_vault::{ArchivePointer, ArchiveVault};

/// Query mode specifying how [`RecallHydrator`] locates relevant archived spans.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "snake_case")]
pub enum RecallMode {
    /// Direct lossless lookup of a specific `archive_id`.
    ByArchiveId { archive_id: String },
    /// All archived spans that read, created, edited, or referenced `file_path`.
    ByFilePath { file_path: String },
    /// All archived spans overlapping `[start_turn..=end_turn]`.
    ByTurnRange { start_turn: usize, end_turn: usize },
    /// Okapi BM25 lexical search over archived message bodies and tool outputs.
    ByKeywordBm25 { query: String, top_k: usize },
    /// Hybrid Reciprocal Rank Fusion (RRF) combining BM25 query + optional file hint + recency.
    HybridMultiSignal {
        query: String,
        file_hint: Option<String>,
        top_k: usize,
    },
}

/// Token-bounded recall request submitted to [`RecallHydrator::hydrate`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecallQuery {
    pub mode: RecallMode,
    pub max_token_budget: usize,
    pub max_chars_per_message: usize,
}

impl RecallQuery {
    /// Convenience constructor for a hybrid multi-signal query with sensible per-message limits.
    pub fn hybrid(
        query: impl Into<String>,
        file_hint: Option<String>,
        max_token_budget: usize,
    ) -> Self {
        Self {
            mode: RecallMode::HybridMultiSignal {
                query: query.into(),
                file_hint,
                top_k: 5,
            },
            max_token_budget,
            max_chars_per_message: 1600,
        }
    }
}

/// Single hydrated archive span view fitted inside [`HydratedRecallPacket`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecalledSpanView {
    pub pointer: ArchivePointer,
    pub relevance_score: f64,
    pub recalled_messages: Vec<ContextMessage>,
    pub truncated_due_to_budget: bool,
    pub allocated_tokens: usize,
}

/// Budget-compliant recall response ready for injection as a tool output or RAG context block.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HydratedRecallPacket {
    pub max_token_budget: usize,
    pub total_used_tokens: usize,
    pub matched_span_count: usize,
    pub spans: Vec<RecalledSpanView>,
    pub formatted_xml_block: String,
}

/// Stateless hydrator executing [`RecallQuery`] plans against [`ArchiveVault`].
#[derive(Debug, Clone, Default)]
pub struct RecallHydrator {
    rrf_k: f64,
}

impl RecallHydrator {
    /// Constructs a new [`RecallHydrator`] with standard Reciprocal Rank Fusion constant `k = 60.0`.
    pub const fn new() -> Self {
        Self { rrf_k: 60.0 }
    }

    /// Executes `request` against `vault`, packing matching verbatim turns up to `request.max_token_budget`.
    pub fn hydrate(
        &self,
        request: &RecallQuery,
        vault: &ArchiveVault,
        tokenizer: &CalibratedTokenizer,
        provider: ProviderFamily,
        model_id: &str,
    ) -> Result<HydratedRecallPacket> {
        let ranked_candidates = self.rank_candidates(&request.mode, vault)?;
        let matched_span_count = ranked_candidates.len();
        let family = crate::context_engine::tokenizer::TokenizerFamily::infer(provider, model_id);

        let mut remaining_budget = request.max_token_budget;
        let mut total_used_tokens = 0_usize;
        let mut spans = Vec::new();
        let mut xml = String::from("<recalled_archive_context>\n");

        for (pointer, score) in ranked_candidates {
            if remaining_budget < 24 {
                break;
            }
            let all_msgs = vault.expand_by_id(&pointer.archive_id)?;
            let mut span_xml = format!(
                "  <archive_span id=\"{}\" turns=\"{}..={}\" score=\"{:.4}\">\n",
                pointer.archive_id, pointer.start_turn, pointer.end_turn, score
            );
            let header_overhead = tokenizer
                .estimate_text_for_model(family, model_id, &span_xml)
                .calibrated_tokens
                + 8;
            if header_overhead >= remaining_budget {
                break;
            }

            let mut span_used = header_overhead;
            let mut kept_msgs = Vec::new();
            let mut truncated = false;

            for msg in all_msgs {
                let rendered = format!(
                    "    [turn={} role={}] {}\n",
                    msg.turn_index,
                    msg.role.as_str(),
                    truncate_utf8_chars(
                        msg.flattened_text().trim(),
                        request.max_chars_per_message.max(80)
                    )
                );
                let line_tokens = tokenizer
                    .estimate_text_for_model(family, model_id, &rendered)
                    .calibrated_tokens
                    .max(1);

                if span_used + line_tokens > remaining_budget {
                    truncated = true;
                    span_xml.push_str("    ... [remaining messages in span omitted due to recall token budget] ...\n");
                    break;
                }

                span_used += line_tokens;
                span_xml.push_str(&rendered);
                kept_msgs.push(msg);
            }

            if kept_msgs.is_empty() {
                continue;
            }

            span_xml.push_str("  </archive_span>\n");
            xml.push_str(&span_xml);
            remaining_budget = remaining_budget.saturating_sub(span_used);
            total_used_tokens += span_used;

            spans.push(RecalledSpanView {
                pointer,
                relevance_score: score,
                recalled_messages: kept_msgs,
                truncated_due_to_budget: truncated,
                allocated_tokens: span_used,
            });
        }

        xml.push_str("</recalled_archive_context>");

        Ok(HydratedRecallPacket {
            max_token_budget: request.max_token_budget,
            total_used_tokens,
            matched_span_count,
            spans,
            formatted_xml_block: xml,
        })
    }

    fn rank_candidates(
        &self,
        mode: &RecallMode,
        vault: &ArchiveVault,
    ) -> Result<Vec<(ArchivePointer, f64)>> {
        match mode {
            RecallMode::ByArchiveId { archive_id } => {
                // Verify existence eagerly so explicit ID lookup surfaces ArtifactNotFound on typo.
                let _ = vault.expand_by_id(archive_id)?;
                let found = vault
                    .export_portable_bundle()
                    .into_iter()
                    .find(|r| &r.pointer.archive_id == archive_id)
                    .map(|r| (r.pointer, 1.0));
                Ok(found.into_iter().collect())
            }
            RecallMode::ByFilePath { file_path } => {
                let mut hits: Vec<(ArchivePointer, f64)> = vault
                    .recall_by_file_path(file_path)
                    .into_iter()
                    .map(|p| {
                        let recency = 1.0 + (p.end_turn as f64) * 0.001;
                        (p, recency)
                    })
                    .collect();
                hits.sort_by(|a, b| b.1.total_cmp(&a.1));
                Ok(hits)
            }
            RecallMode::ByTurnRange {
                start_turn,
                end_turn,
            } => {
                let mut hits: Vec<(ArchivePointer, f64)> = vault
                    .recall_turn_range(*start_turn, *end_turn)
                    .into_iter()
                    .map(|p| (p, 1.0))
                    .collect();
                hits.sort_by_key(|(p, _)| p.start_turn);
                Ok(hits)
            }
            RecallMode::ByKeywordBm25 { query, top_k } => Ok(vault
                .search_bm25(query, *top_k)
                .into_iter()
                .map(|h| (h.pointer, h.bm25_score))
                .collect()),
            RecallMode::HybridMultiSignal {
                query,
                file_hint,
                top_k,
            } => {
                let mut rrf_scores: BTreeMap<String, (ArchivePointer, f64)> = BTreeMap::new();

                // Signal 1: BM25 lexical rank
                let bm25_hits = vault.search_bm25(query, (*top_k * 3).max(10));
                for (rank, hit) in bm25_hits.into_iter().enumerate() {
                    let rrf = 1.0 / (self.rrf_k + (rank + 1) as f64);
                    rrf_scores
                        .entry(hit.archive_id)
                        .and_modify(|e| e.1 += rrf)
                        .or_insert((hit.pointer, rrf));
                }

                // Signal 2: File path affinity rank
                if let Some(fh) = file_hint {
                    let mut path_hits = vault.recall_by_file_path(fh);
                    path_hits.sort_by(|a, b| b.end_turn.cmp(&a.end_turn));
                    for (rank, ptr) in path_hits.into_iter().enumerate() {
                        let rrf = 1.25 / (self.rrf_k + (rank + 1) as f64);
                        rrf_scores
                            .entry(ptr.archive_id.clone())
                            .and_modify(|e| e.1 += rrf)
                            .or_insert((ptr, rrf));
                    }
                }

                // Signal 3: Subtle recency tie-breaker across fused candidates
                let mut fused: Vec<(ArchivePointer, f64)> = rrf_scores
                    .into_values()
                    .map(|(p, s)| {
                        let recency_bonus = (p.end_turn as f64) * 1e-5;
                        (p, s + recency_bonus)
                    })
                    .collect();

                fused.sort_by(|a, b| {
                    b.1.total_cmp(&a.1)
                        .then_with(|| a.0.archive_id.cmp(&b.0.archive_id))
                });
                fused.truncate(*top_k);
                Ok(fused)
            }
        }
    }
}
