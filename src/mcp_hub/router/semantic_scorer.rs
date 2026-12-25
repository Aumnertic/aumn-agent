//! Pure-Rust Dense Semantic Feature-Hashing Embedder, Co-Occurrence Affinity
//! Tracker, Reciprocal Rank Fusion (RRF), and Maximal Marginal Relevance (MMR).

use std::collections::{BTreeMap, VecDeque};

use serde::{Deserialize, Serialize};

use crate::mcp_hub::router::bm25_index::{Bm25SearchHit, ToolIndexDocument};
use crate::mcp_hub::router::tokenizer::{ParsedToolQuery, ToolQueryAnalyzer, char_trigrams};

/// Dimensionality of the signed random-projection count-sketch vector space.
pub const EMBEDDING_DIM: usize = 256;

/// L2-normalized dense vector representation of a tool schema or query.
#[derive(Debug, Clone)]
pub struct DenseEmbedding {
    pub coords: [f32; EMBEDDING_DIM],
}

impl DenseEmbedding {
    pub fn zero() -> Self {
        Self {
            coords: [0.0; EMBEDDING_DIM],
        }
    }

    pub fn cosine_similarity(&self, other: &Self) -> f64 {
        let mut dot = 0.0f32;
        for i in 0..EMBEDDING_DIM {
            dot += self.coords[i] * other.coords[i];
        }
        f64::from(dot.clamp(-1.0, 1.0))
    }
}

/// Final hybrid-ranked result emitted by `SemanticHybridRanker`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridToolMatch {
    pub public_alias: String,
    pub server_id: String,
    pub fused_score: f64,
    pub bm25_score: f64,
    pub semantic_cosine: f64,
    pub affinity_boost: f64,
    pub matched_terms: Vec<String>,
}

/// Computes a deterministic 256-dim signed random-projection vector from
/// weighted unigrams, word bigrams, synonym projections, and character 3-grams
/// (Weinberger et al. feature hashing preserving inner products in expectation).
pub fn embed_weighted_features<'a, I>(features: I) -> DenseEmbedding
where
    I: IntoIterator<Item = (&'a str, f32)>,
{
    let mut raw = [0.0f32; EMBEDDING_DIM];
    for (feat, weight) in features {
        if feat.is_empty() || weight == 0.0 {
            continue;
        }
        let h1 = splitmix64_hash(feat.as_bytes(), 0x243F_6A88_85A3_08D3);
        let h2 = splitmix64_hash(feat.as_bytes(), 0x1319_8A2E_0370_7344);
        let bucket_a = (h1 as usize) & (EMBEDDING_DIM - 1);
        let sign_a = if (h1 >> 63) == 0 { 1.0f32 } else { -1.0f32 };
        raw[bucket_a] += sign_a * weight;

        // Second projection tap lowers collision variance:
        let bucket_b = (h2 as usize) & (EMBEDDING_DIM - 1);
        let sign_b = if (h2 >> 63) == 0 { 1.0f32 } else { -1.0f32 };
        raw[bucket_b] += sign_b * (weight * 0.5);
    }

    let mut norm_sq = 0.0f32;
    for &v in &raw {
        norm_sq += v * v;
    }
    if norm_sq > 1e-12 {
        let inv_norm = 1.0 / norm_sq.sqrt();
        for v in &mut raw {
            *v *= inv_norm;
        }
    }
    DenseEmbedding { coords: raw }
}

fn splitmix64_hash(bytes: &[u8], seed: u64) -> u64 {
    let mut h = seed ^ (bytes.len() as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    for &b in bytes {
        h ^= u64::from(b);
        h = (h ^ (h >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        h = (h ^ (h >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    }
    h ^ (h >> 31)
}

#[derive(Debug, Clone)]
struct EmbeddedToolEntry {
    server_id: String,
    is_read_only: bool,
    vector: DenseEmbedding,
}

/// Hybrid semantic vector store, workflow co-occurrence affinity matrix, and
/// Reciprocal Rank Fusion (RRF) + Maximal Marginal Relevance (MMR) ranker.
#[derive(Debug, Clone)]
pub struct SemanticHybridRanker {
    entries: BTreeMap<String, EmbeddedToolEntry>,
    /// `(prev_tool_alias, next_tool_alias) -> transition count`
    transitions: BTreeMap<(String, String), u32>,
    prev_total: BTreeMap<String, u32>,
    recent_by_session: BTreeMap<String, VecDeque<String>>,
    rrf_k: f64,
    mmr_lambda: f64,
}

impl Default for SemanticHybridRanker {
    fn default() -> Self {
        Self::new(60.0, 0.80)
    }
}

impl SemanticHybridRanker {
    pub fn new(rrf_k: f64, mmr_lambda: f64) -> Self {
        Self {
            entries: BTreeMap::new(),
            transitions: BTreeMap::new(),
            prev_total: BTreeMap::new(),
            recent_by_session: BTreeMap::new(),
            rrf_k: rrf_k.max(1.0),
            mmr_lambda: mmr_lambda.clamp(0.2, 1.0),
        }
    }

    pub fn upsert_document(&mut self, doc: &ToolIndexDocument, analyzer: &ToolQueryAnalyzer) {
        let vec = build_doc_embedding(doc, analyzer);
        self.entries.insert(
            doc.public_alias.clone(),
            EmbeddedToolEntry {
                server_id: doc.server_id.clone(),
                is_read_only: doc.is_read_only,
                vector: vec,
            },
        );
    }

    pub fn remove_document(&mut self, public_alias: &str) {
        self.entries.remove(public_alias);
    }

    pub fn remove_server(&mut self, server_id: &str) {
        self.entries.retain(|_, e| e.server_id != server_id);
    }

    /// Records an actual tool execution inside `session_id`, updating the
    /// Markov co-occurrence matrix `P(tool_next | tool_prev)` so subsequent
    /// `tool_search` calls surface natural follow-up tools higher.
    pub fn record_tool_usage(&mut self, session_id: &str, public_alias: &str) {
        let history = self
            .recent_by_session
            .entry(session_id.to_owned())
            .or_default();
        if let Some(prev) = history.back()
            && prev != public_alias
        {
            *self
                .transitions
                .entry((prev.clone(), public_alias.to_owned()))
                .or_insert(0) += 1;
            *self.prev_total.entry(prev.clone()).or_insert(0) += 1;
        }
        if history.len() >= 8 {
            history.pop_front();
        }
        history.push_back(public_alias.to_owned());
    }

    /// Combines BM25F hits with dense vector cosine search via Reciprocal Rank
    /// Fusion (RRF), adds workflow co-occurrence affinity, and applies Maximal
    /// Marginal Relevance (MMR) to diversify top-K results.
    pub fn rank_hybrid(
        &self,
        parsed: &ParsedToolQuery,
        bm25_hits: &[Bm25SearchHit],
        session_id: Option<&str>,
        top_k: usize,
    ) -> Vec<HybridToolMatch> {
        if self.entries.is_empty() || top_k == 0 {
            return Vec::new();
        }

        let query_vec = build_query_embedding(parsed);

        // Compute dense cosine ranking across filter-passing entries:
        let mut dense_scored: Vec<(&String, f64)> = self
            .entries
            .iter()
            .filter(|(_, entry)| {
                (!parsed.require_read_only || entry.is_read_only)
                    && (parsed.server_filters.is_empty()
                        || parsed
                            .server_filters
                            .contains(&entry.server_id.to_lowercase()))
            })
            .map(|(alias, entry)| (alias, query_vec.cosine_similarity(&entry.vector)))
            .filter(|(_, sim)| *sim > 0.05)
            .collect();

        dense_scored.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(b.0))
        });

        let mut bm25_rank_map: BTreeMap<&str, (usize, &Bm25SearchHit)> = BTreeMap::new();
        for (idx, hit) in bm25_hits.iter().enumerate() {
            bm25_rank_map.insert(hit.public_alias.as_str(), (idx + 1, hit));
        }

        let mut dense_rank_map: BTreeMap<&str, (usize, f64)> = BTreeMap::new();
        for (idx, (alias, sim)) in dense_scored.iter().take(top_k * 6).enumerate() {
            dense_rank_map.insert(alias.as_str(), (idx + 1, *sim));
        }

        let mut union_aliases: Vec<&str> = bm25_rank_map.keys().copied().collect();
        for &alias in dense_rank_map.keys() {
            // Only admit pure-dense hits if there were no strict `+mandatory` terms violated:
            if parsed.mandatory_terms.is_empty() && !bm25_rank_map.contains_key(alias) {
                union_aliases.push(alias);
            }
        }

        let last_used_tool = session_id
            .and_then(|sid| self.recent_by_session.get(sid))
            .and_then(VecDeque::back);

        let mut fused_pool: Vec<HybridToolMatch> = Vec::with_capacity(union_aliases.len());
        for alias in union_aliases {
            let Some(entry) = self.entries.get(alias) else {
                continue;
            };
            let mut rrf = 0.0;
            let mut bm25_score = 0.0;
            let mut matched_terms = Vec::new();
            if let Some(&(rank, hit)) = bm25_rank_map.get(alias) {
                rrf += 1.0 / (self.rrf_k + rank as f64);
                bm25_score = hit.score;
                matched_terms = hit.matched_terms.clone();
            }
            let semantic_cosine = if let Some(&(rank, sim)) = dense_rank_map.get(alias) {
                rrf += 0.85 / (self.rrf_k + rank as f64);
                sim
            } else {
                query_vec.cosine_similarity(&entry.vector).max(0.0)
            };

            let affinity_boost = if let Some(prev) = last_used_tool {
                self.transition_probability(prev, alias) * 0.012
            } else {
                0.0
            };

            fused_pool.push(HybridToolMatch {
                public_alias: alias.to_owned(),
                server_id: entry.server_id.clone(),
                fused_score: rrf + affinity_boost + (semantic_cosine * 0.004),
                bm25_score,
                semantic_cosine,
                affinity_boost,
                matched_terms,
            });
        }

        fused_pool.sort_by(|a, b| {
            b.fused_score
                .partial_cmp(&a.fused_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.public_alias.cmp(&b.public_alias))
        });

        self.apply_mmr_diversity(fused_pool, top_k)
    }

    fn transition_probability(&self, prev: &str, candidate: &str) -> f64 {
        let Some(&tot) = self.prev_total.get(prev) else {
            return 0.0;
        };
        if tot == 0 {
            return 0.0;
        }
        let count = self
            .transitions
            .get(&(prev.to_owned(), candidate.to_owned()))
            .copied()
            .unwrap_or(0);
        f64::from(count) / f64::from(tot)
    }

    fn apply_mmr_diversity(
        &self,
        mut candidates: Vec<HybridToolMatch>,
        top_k: usize,
    ) -> Vec<HybridToolMatch> {
        if candidates.len() <= 1 || self.mmr_lambda >= 0.999 {
            candidates.truncate(top_k);
            return candidates;
        }
        let max_base = candidates
            .first()
            .map_or(1.0, |c| c.fused_score.max(1e-9));
        let mut selected: Vec<HybridToolMatch> = Vec::with_capacity(top_k.min(candidates.len()));

        while selected.len() < top_k && !candidates.is_empty() {
            if selected.is_empty() {
                selected.push(candidates.remove(0));
                continue;
            }
            let mut best_idx = 0usize;
            let mut best_mmr = f64::NEG_INFINITY;

            for (idx, cand) in candidates.iter().enumerate() {
                let norm_rel = cand.fused_score / max_base;
                let max_sim = self.max_similarity_to_selected(&cand.public_alias, &selected);
                let mmr = self.mmr_lambda * norm_rel - (1.0 - self.mmr_lambda) * max_sim;
                if mmr > best_mmr {
                    best_mmr = mmr;
                    best_idx = idx;
                }
            }
            selected.push(candidates.remove(best_idx));
        }
        selected
    }

    fn max_similarity_to_selected(&self, alias: &str, selected: &[HybridToolMatch]) -> f64 {
        let Some(cand_entry) = self.entries.get(alias) else {
            return 0.0;
        };
        let mut max_sim = 0.0f64;
        for sel in selected {
            if let Some(sel_entry) = self.entries.get(&sel.public_alias) {
                let sim = cand_entry.vector.cosine_similarity(&sel_entry.vector);
                if sim > max_sim {
                    max_sim = sim;
                }
            }
        }
        max_sim
    }
}

fn build_doc_embedding(doc: &ToolIndexDocument, analyzer: &ToolQueryAnalyzer) -> DenseEmbedding {
    let mut owned_features: Vec<(String, f32)> = Vec::new();

    let name_tokens =
        analyzer.analyze_for_index(&format!("{} {}", doc.public_alias, doc.raw_tool_name), false);
    for t in &name_tokens {
        owned_features.push((format!("w:{t}"), 3.2));
    }
    for win in name_tokens.windows(2) {
        owned_features.push((format!("bg:{}_{}", win[0], win[1]), 2.4));
    }
    for g in char_trigrams(&doc.raw_tool_name) {
        owned_features.push((format!("g:{g}"), 0.8));
    }
    for s in analyzer.analyze_for_index(&doc.server_id, false) {
        owned_features.push((format!("w:{s}"), 1.8));
    }
    for p in &doc.parameter_names {
        for pt in analyzer.analyze_for_index(p, false) {
            owned_features.push((format!("w:{pt}"), 1.5));
        }
    }
    let desc_tokens = analyzer.analyze_for_index(
        &format!("{} {}", doc.description, doc.parameter_descriptions),
        false,
    );
    for dt in desc_tokens {
        owned_features.push((format!("w:{dt}"), 1.0));
    }

    embed_weighted_features(owned_features.iter().map(|(s, w)| (s.as_str(), *w)))
}

fn build_query_embedding(parsed: &ParsedToolQuery) -> DenseEmbedding {
    let mut owned_features: Vec<(String, f32)> = Vec::new();
    for t in &parsed.primary_terms {
        owned_features.push((format!("w:{t}"), 2.8));
    }
    for win in parsed.primary_terms.windows(2) {
        owned_features.push((format!("bg:{}_{}", win[0], win[1]), 2.0));
    }
    for syn in &parsed.expanded_synonyms {
        owned_features.push((format!("w:{syn}"), 1.3));
    }
    for g in char_trigrams(&parsed.raw_query) {
        owned_features.push((format!("g:{g}"), 0.5));
    }
    embed_weighted_features(owned_features.iter().map(|(s, w)| (s.as_str(), *w)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hybrid_rrf_and_cooccurrence_affinity_boost_followup_tool() {
        let analyzer = ToolQueryAnalyzer::default();
        let mut ranker = SemanticHybridRanker::default();
        let doc_a = ToolIndexDocument::from_schema(
            "github_get_pr",
            "github",
            "get_pr",
            "Fetch pull request metadata",
            &json!({"type":"object"}),
            true,
            80,
        );
        let doc_b = ToolIndexDocument::from_schema(
            "github_approve_pr",
            "github",
            "approve_pr",
            "Submit pull request review approval",
            &json!({"type":"object"}),
            false,
            85,
        );
        ranker.upsert_document(&doc_a, &analyzer);
        ranker.upsert_document(&doc_b, &analyzer);

        ranker.record_tool_usage("s1", "github_get_pr");
        ranker.record_tool_usage("s1", "github_approve_pr");
        ranker.record_tool_usage("s2", "github_get_pr");

        let parsed = analyzer.parse_query("pull request");
        let ranked = ranker.rank_hybrid(&parsed, &[], Some("s2"), 5);
        assert_eq!(ranked.len(), 2);
        let approve_hit = ranked
            .iter()
            .find(|m| m.public_alias == "github_approve_pr")
            .unwrap();
        assert!(approve_hit.affinity_boost > 0.0);
    }
}
