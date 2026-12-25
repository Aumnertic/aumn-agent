//! Adaptive Search Query Planner & BM25 Evidence Passage Chunker.
//!
//! Formulates diversified, non-redundant search queries from prioritized
//! `QuestionNode` allocations (including adversarial counter-evidence queries
//! and primary-source operators) and extracts exact UTF-8 byte-span anchored
//! `EvidencePassage` windows ranked by Okapi BM25 relevance.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    TextSpan, deterministic_digest_hex, jaccard_token_similarity, tokenize_content_terms,
    research::{
        credibility::{CredibilityProfile, EvidencePassage, SourceDocument},
        curiosity_budget::{CuriosityAllocationItem, ExplorationAction},
        question_tree::{QuestionIntent, QuestionNode, QuestionNodeId, QuestionTree},
    },
};

/// Query perspective variant preventing single-angle confirmation bias.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueryStrategy {
    PrimaryAnchor,
    QuantitativeBenchmark,
    AdversarialFalsification,
    IndependentTriangulation,
    TemporalUpdate,
}

/// Concrete search query dispatched to an `EvidenceProvider`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PlannedSearchQuery {
    pub query_id: String,
    pub target_node_id: QuestionNodeId,
    pub strategy: QueryStrategy,
    pub query_string: String,
    /// Domains already backing `target_node_id` that should be excluded or down-weighted for triangulation.
    pub exclude_domains: Vec<String>,
    pub preferred_year_floor: Option<u16>,
}

/// Configuration for query formulation and passage window chunking.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QueryPlannerConfig {
    /// Maximum token Jaccard similarity against any previously executed query.
    pub history_dedup_threshold: f64,
    /// Target sentences per extracted passage window.
    pub sentences_per_passage: usize,
    /// Sentence stride between sliding windows (`1` = overlapping, `2` = half-overlap).
    pub sentence_stride: usize,
    /// Maximum passages retained per document for a single question node.
    pub max_passages_per_doc: usize,
    /// Minimum BM25 score required for a passage to enter the evidence pool.
    pub min_bm25_score: f64,
    /// Okapi BM25 `k1` term-frequency saturation parameter.
    pub bm25_k1: f64,
    /// Okapi BM25 `b` document-length normalization parameter.
    pub bm25_b: f64,
}

impl Default for QueryPlannerConfig {
    fn default() -> Self {
        Self {
            history_dedup_threshold: 0.78,
            sentences_per_passage: 2,
            sentence_stride: 1,
            max_passages_per_doc: 4,
            min_bm25_score: 0.35,
            bm25_k1: 1.5,
            bm25_b: 0.75,
        }
    }
}

/// Stateful query planner tracking historical queries to prevent redundant retrieval loops.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct QueryPlanner {
    pub config: QueryPlannerConfig,
    executed_queries: Vec<String>,
}

impl QueryPlanner {
    pub fn new(config: QueryPlannerConfig) -> Self {
        Self {
            config,
            executed_queries: Vec::new(),
        }
    }

    pub fn executed_history(&self) -> &[String] {
        &self.executed_queries
    }

    /// Synthesizes deduplicated queries for all items in the current curiosity allocation wave.
    pub fn build_queries_for_wave(
        &mut self,
        tree: &QuestionTree,
        allocations: &[CuriosityAllocationItem],
    ) -> Vec<PlannedSearchQuery> {
        let year_floor = tree
            .analysis
            .temporal_anchors
            .iter()
            .filter_map(|y| y.parse::<u16>().ok())
            .min();

        let mut planned = Vec::new();

        for item in allocations {
            let Some(node) = tree.get(&item.node_id) else {
                continue;
            };
            let candidates = synthesize_node_query_variants(node, &item.action, &tree.analysis.named_entities);
            let mut emitted_for_node = 0usize;

            for (strategy, raw_q) in candidates {
                if emitted_for_node >= item.allocated_queries.max(1) {
                    break;
                }
                let normalized = raw_q.split_whitespace().collect::<Vec<_>>().join(" ");
                if normalized.is_empty() || self.is_near_duplicate(&normalized) {
                    continue;
                }

                let exclude_domains = if matches!(
                    item.action,
                    ExplorationAction::TriangulateSingleSource | ExplorationAction::VerifyContradiction
                ) {
                    node.corroborating_domains.iter().cloned().collect()
                } else {
                    Vec::new()
                };

                let qid = format!(
                    "sq-{}",
                    deterministic_digest_hex(&format!("{}:{normalized}", node.id), 8)
                );
                self.executed_queries.push(normalized.clone());
                planned.push(PlannedSearchQuery {
                    query_id: qid,
                    target_node_id: node.id.clone(),
                    strategy,
                    query_string: normalized,
                    exclude_domains,
                    preferred_year_floor: year_floor,
                });
                emitted_for_node += 1;
            }
        }

        planned
    }

    fn is_near_duplicate(&self, candidate: &str) -> bool {
        self.executed_queries
            .iter()
            .any(|prev| jaccard_token_similarity(prev, candidate) >= self.config.history_dedup_threshold)
    }

    /// Segments documents into exact UTF-8 byte-span passages and ranks them via Okapi BM25
    /// against `node`'s prompt and focus terms.
    pub fn extract_ranked_passages(
        &self,
        node: &QuestionNode,
        docs: &[SourceDocument],
        credibility_map: &BTreeMap<String, CredibilityProfile>,
    ) -> Vec<EvidencePassage> {
        if docs.is_empty() {
            return Vec::new();
        }

        let mut query_terms = tokenize_content_terms(&node.prompt);
        for ft in &node.focus_terms {
            let lower = ft.to_lowercase();
            if !query_terms.contains(&lower) {
                query_terms.push(lower);
            }
        }
        if query_terms.is_empty() {
            return Vec::new();
        }

        // First collect all candidate windows across all documents to compute corpus IDF & avgdl
        struct RawWindow<'a> {
            doc: &'a SourceDocument,
            span: TextSpan,
            text: &'a str,
            tokens: Vec<String>,
        }

        let mut windows: Vec<RawWindow<'_>> = Vec::new();
        let win_size = self.config.sentences_per_passage.max(1);
        let stride = self.config.sentence_stride.max(1);

        for doc in docs {
            let sentence_spans = split_sentence_byte_spans(&doc.raw_text);
            if sentence_spans.is_empty() {
                continue;
            }
            let mut idx = 0usize;
            while idx < sentence_spans.len() {
                let end_idx = (idx + win_size).min(sentence_spans.len());
                let span = TextSpan::new(
                    sentence_spans[idx].start_byte,
                    sentence_spans[end_idx - 1].end_byte,
                );
                if let Some(slice) = span.slice(&doc.raw_text) {
                    let tokens = tokenize_content_terms(slice);
                    if !tokens.is_empty() {
                        windows.push(RawWindow {
                            doc,
                            span,
                            text: slice,
                            tokens,
                        });
                    }
                }
                if end_idx == sentence_spans.len() {
                    break;
                }
                idx += stride;
            }
        }

        if windows.is_empty() {
            return Vec::new();
        }

        let n_windows = windows.len() as f64;
        let avgdl = windows.iter().map(|w| w.tokens.len()).sum::<usize>() as f64 / n_windows;

        let mut doc_freq: BTreeMap<&str, usize> = BTreeMap::new();
        for q in &query_terms {
            let df = windows
                .iter()
                .filter(|w| w.tokens.iter().any(|t| t == q))
                .count();
            doc_freq.insert(q.as_str(), df);
        }

        let k1 = self.config.bm25_k1;
        let b = self.config.bm25_b;
        let mut per_doc_candidates: BTreeMap<String, Vec<EvidencePassage>> = BTreeMap::new();

        for w in windows {
            let dl = w.tokens.len() as f64;
            let mut tf_map: BTreeMap<&str, usize> = BTreeMap::new();
            for tok in &w.tokens {
                *tf_map.entry(tok.as_str()).or_insert(0) += 1;
            }

            let mut bm25 = 0.0;
            let mut matched_unique = 0usize;
            for q in &query_terms {
                let tf = *tf_map.get(q.as_str()).unwrap_or(&0) as f64;
                if tf <= 0.0 {
                    continue;
                }
                matched_unique += 1;
                let df = *doc_freq.get(q.as_str()).unwrap_or(&0) as f64;
                // Robertson-Sparck Jones smoothed IDF (non-negative)
                let idf = (1.0 + (n_windows - df + 0.5) / (df + 0.5)).ln();
                let numer = tf * (k1 + 1.0);
                let denom = tf + k1 * (1.0 - b + b * (dl / avgdl.max(1.0)));
                bm25 += idf * (numer / denom);
            }

            // Bonus for numeric density when the question intent is Quantitative or Comparative
            if matches!(
                node.intent,
                QuestionIntent::Quantitative | QuestionIntent::Comparative
            ) && w.text.chars().any(|c| c.is_ascii_digit())
            {
                bm25 *= 1.15;
            }

            if matched_unique == 0 || bm25 < self.config.min_bm25_score {
                continue;
            }

            let cred = credibility_map
                .get(&w.doc.doc_id)
                .map(|p| p.composite_score)
                .unwrap_or(0.60);

            let passage_id = format!(
                "pas-{}",
                deterministic_digest_hex(
                    &format!("{}:{}:{}", w.doc.doc_id, w.span.start_byte, w.span.end_byte),
                    10,
                )
            );
            let passage = EvidencePassage {
                passage_id,
                doc_id: w.doc.doc_id.clone(),
                root_domain: w.doc.root_domain(),
                span: w.span,
                quote: w.text.to_string(),
                relevance_score: bm25,
                source_credibility: cred,
            };

            per_doc_candidates
                .entry(w.doc.doc_id.clone())
                .or_default()
                .push(passage);
        }

        // Non-maximum suppression per document so overlapping sliding windows don't duplicate spans
        let mut final_passages = Vec::new();
        for (_, mut list) in per_doc_candidates {
            list.sort_by(|a, b| {
                b.relevance_score
                    .partial_cmp(&a.relevance_score)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let mut kept: Vec<EvidencePassage> = Vec::new();
            for cand in list {
                if kept.len() >= self.config.max_passages_per_doc {
                    break;
                }
                if kept.iter().any(|k| k.span.overlaps(&cand.span)) {
                    continue;
                }
                kept.push(cand);
            }
            final_passages.extend(kept);
        }

        final_passages.sort_by(|a, b| {
            let sa = a.relevance_score * (0.55 + 0.45 * a.source_credibility);
            let sb = b.relevance_score * (0.55 + 0.45 * b.source_credibility);
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        final_passages
    }
}

fn synthesize_node_query_variants(
    node: &QuestionNode,
    action: &ExplorationAction,
    global_entities: &[String],
) -> Vec<(QueryStrategy, String)> {
    let mut base_terms: Vec<String> = Vec::new();
    for ent in global_entities.iter().take(2) {
        base_terms.push(ent.clone());
    }
    for ft in &node.focus_terms {
        if !base_terms.iter().any(|t| t.eq_ignore_ascii_case(ft)) {
            base_terms.push(ft.clone());
        }
        if base_terms.len() >= 6 {
            break;
        }
    }
    let core = if base_terms.is_empty() {
        node.prompt.clone()
    } else {
        base_terms.join(" ")
    };

    let mut variants = Vec::new();
    match action {
        ExplorationAction::VerifyContradiction => {
            variants.push((
                QueryStrategy::AdversarialFalsification,
                format!("{core} empirical benchmark discrepancy evaluation primary data"),
            ));
            variants.push((
                QueryStrategy::IndependentTriangulation,
                format!("{core} limitations counter-evidence peer reviewed study"),
            ));
        }
        ExplorationAction::TriangulateSingleSource => {
            variants.push((
                QueryStrategy::IndependentTriangulation,
                format!("{core} independent verification specification measurement"),
            ));
        }
        _ => {}
    }

    match node.intent {
        QuestionIntent::Quantitative => {
            variants.push((
                QueryStrategy::QuantitativeBenchmark,
                format!("{core} benchmark metrics latency throughput dataset"),
            ));
        }
        QuestionIntent::Comparative => {
            variants.push((
                QueryStrategy::PrimaryAnchor,
                format!("{core} comparison trade-offs empirical performance"),
            ));
        }
        QuestionIntent::RiskVerification | QuestionIntent::CounterEvidence => {
            variants.push((
                QueryStrategy::AdversarialFalsification,
                format!("{core} failure modes risks edge cases postmortem"),
            ));
        }
        QuestionIntent::Temporal => {
            variants.push((
                QueryStrategy::TemporalUpdate,
                format!("{core} changelog recent updates timeline"),
            ));
        }
        _ => {
            variants.push((
                QueryStrategy::PrimaryAnchor,
                format!("{core} architecture specification technical overview"),
            ));
        }
    }

    // Add direct prompt fallback in case focus-term variant collided with history
    variants.push((QueryStrategy::PrimaryAnchor, node.prompt.clone()));
    variants
}

/// Splits UTF-8 text into trimmed sentence byte spans, preserving exact character boundaries
/// and avoiding false splits on decimal numbers (`3.14`), version tags (`v1.2`), or common abbreviations.
pub fn split_sentence_byte_spans(text: &str) -> Vec<TextSpan> {
    const ABBREVIATIONS: &[&str] = &[
        "dr", "mr", "mrs", "ms", "prof", "inc", "ltd", "corp", "vs", "etc", "al", "fig", "eq",
        "no", "vol", "approx", "est",
    ];
    let mut spans = Vec::new();
    let bytes = text.as_bytes();
    let mut seg_start = 0usize;

    let chars_with_idx: Vec<(usize, char)> = text.char_indices().collect();
    for pos in 0..chars_with_idx.len() {
        let (byte_idx, ch) = chars_with_idx[pos];
        let next_char = chars_with_idx.get(pos + 1).map(|&(_, c)| c);

        let is_newline_break = ch == '\n'
            && next_char.is_some_and(|nc| nc == '\n' || nc == '-' || nc == '*');

        let is_punct_terminal = matches!(ch, '.' | '!' | '?') && {
            // Check decimal / version like 3.14 or v1.2
            let prev_is_digit = pos > 0 && chars_with_idx[pos - 1].1.is_ascii_digit();
            let next_is_digit = next_char.is_some_and(|nc| nc.is_ascii_digit());
            if ch == '.' && prev_is_digit && next_is_digit {
                false
            } else if ch == '.' && is_preceded_by_abbreviation(text, byte_idx, ABBREVIATIONS) {
                false
            } else {
                match next_char {
                    None => true,
                    Some(nc) if nc.is_whitespace() => {
                        // Look ahead past whitespace for uppercase, digit, quote, or bullet
                        chars_with_idx[pos + 1..]
                            .iter()
                            .find(|&&(_, c)| !c.is_whitespace())
                            .is_none_or(|&(_, first_non_ws)| {
                                first_non_ws.is_uppercase()
                                    || first_non_ws.is_ascii_digit()
                                    || matches!(first_non_ws, '"' | '\'' | '[' | '(' | '-')
                            })
                    }
                    _ => false,
                }
            }
        };

        if is_newline_break || is_punct_terminal {
            let seg_end = byte_idx + ch.len_utf8();
            push_trimmed_span(text, bytes, seg_start, seg_end, &mut spans);
            seg_start = seg_end;
        }
    }

    if seg_start < text.len() {
        push_trimmed_span(text, bytes, seg_start, text.len(), &mut spans);
    }

    // Deduplicate any empty or identical spans
    let mut seen = BTreeSet::new();
    spans
        .into_iter()
        .filter(|sp| !sp.is_empty() && seen.insert(*sp))
        .collect()
}

fn is_preceded_by_abbreviation(text: &str, dot_byte_idx: usize, abbrevs: &[&str]) -> bool {
    let prefix = &text[..dot_byte_idx];
    let last_word = prefix
        .rsplit(|c: char| !c.is_alphabetic())
        .next()
        .unwrap_or("");
    if last_word.is_empty() {
        return false;
    }
    // Single uppercase initial like "J." or "e.g."
    if last_word.chars().count() == 1 {
        return true;
    }
    let lower = last_word.to_lowercase();
    abbrevs.contains(&lower.as_str())
}

fn push_trimmed_span(
    text: &str,
    _bytes: &[u8],
    raw_start: usize,
    raw_end: usize,
    out: &mut Vec<TextSpan>,
) {
    if raw_start >= raw_end || raw_end > text.len() {
        return;
    }
    let sub = &text[raw_start..raw_end];
    let leading_ws = sub.len() - sub.trim_start().len();
    let trailing_ws = sub.len() - sub.trim_end().len();
    let start = raw_start + leading_ws;
    let end = raw_end.saturating_sub(trailing_ws);
    if start < end && text.is_char_boundary(start) && text.is_char_boundary(end) {
        out.push(TextSpan::new(start, end));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::research::{
        credibility::SourceCredibilityScorer,
        curiosity_budget::{CuriosityAllocator, CuriosityBudgetConfig},
        question_tree::DecomposerConfig,
    };

    #[test]
    fn sentence_splitter_preserves_decimals_abbreviations_and_utf8_spans() {
        let raw = "Dr. Stone measured v2.4 latency at 3.14 ms in Tokyo (東京). Throughput reached 95,000 qps! Did p99 stay below 12.5 ms?";
        let spans = split_sentence_byte_spans(raw);
        assert_eq!(spans.len(), 3);
        assert_eq!(
            spans[0].slice(raw),
            Some("Dr. Stone measured v2.4 latency at 3.14 ms in Tokyo (東京).")
        );
        assert_eq!(spans[1].slice(raw), Some("Throughput reached 95,000 qps!"));
        assert_eq!(
            spans[2].slice(raw),
            Some("Did p99 stay below 12.5 ms?")
        );
    }

    #[test]
    fn query_planner_deduplicates_and_extracts_verified_bm25_passages() {
        let tree = QuestionTree::decompose(
            "Compare Raft vs Paxos commit latency benchmarks",
            DecomposerConfig::default(),
        )
        .expect("tree");
        let alloc = CuriosityAllocator::new(CuriosityBudgetConfig::default()).expect("alloc");
        let wave = alloc.plan_next_iteration(&tree);

        let mut planner = QueryPlanner::default();
        let queries = planner.build_queries_for_wave(&tree, &wave.items);
        assert!(!queries.is_empty());

        let doc = SourceDocument::new(
            "https://usenix.org/conference/nsdi/raft-vs-paxos",
            "Consensus Latency Evaluation",
            "Unrelated preface about conference logistics. Raft achieved median commit latency of 14.2 ms under 5-node WAN replication. Multi-Paxos recorded 13.8 ms median commit latency under identical WAN topology.",
        );
        let scorer = SourceCredibilityScorer::default();
        let (cred_map, _) = scorer.evaluate_corpus(std::slice::from_ref(&doc));

        let node = tree.get(&queries[0].target_node_id).expect("node");
        let passages = planner.extract_ranked_passages(node, std::slice::from_ref(&doc), &cred_map);
        assert!(!passages.is_empty());
        assert!(passages[0].verify_against_document(&doc));
        assert!(passages[0].quote.contains("latency"));
    }
}
