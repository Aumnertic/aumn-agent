//! Hybrid Memory Retrieval Engine combining:
//! - Multi-field BM25F + Jieba CJK + character n-gram lexical search,
//! - Pure-Rust HNSW + INT8 scalar-quantized vector search,
//! - Optional Graphiti Personalized PageRank (PPR) entity-linked boost channel,
//! - Weighted Reciprocal Rank Fusion (RRF),
//! - Maximal Marginal Relevance (MMR) diversity reranking,
//! - Metadata & Temporal Filter AST evaluation and SQLite persistence.

use std::collections::{BTreeMap, BTreeSet};

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use super::embedder::{MultilingualFeatureHashEmbedder, TextEmbedder};
use super::filter_ast::{FilterExpr, HybridDocMetadata};
use super::hnsw_index::{HnswConfig, HnswQuantizedIndex};
use super::lexical_bm25f::{Bm25fConfig, Bm25fLexicalIndex, LexicalDocument};
use super::quantization::VectorMetric;
use super::types::CognitiveMemoryError;

const HYBRID_DOCS_DDL: &str = r#"
CREATE TABLE IF NOT EXISTS cm_hybrid_documents (
    doc_id          TEXT PRIMARY KEY,
    title           TEXT NOT NULL,
    body            TEXT NOT NULL,
    tags_text       TEXT NOT NULL,
    entities_text   TEXT NOT NULL,
    metadata_json   TEXT NOT NULL
);
"#;

/// Full hybrid document stored inside `HybridMemoryRetriever`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridMemoryDocument {
    pub lexical: LexicalDocument,
    pub metadata: HybridDocMetadata,
}

impl HybridMemoryDocument {
    pub fn new(
        doc_id: impl Into<String>,
        source_kind: impl Into<String>,
        title: impl Into<String>,
        body: impl Into<String>,
        timestamp_ms: i64,
    ) -> Self {
        let id_str = doc_id.into();
        Self {
            lexical: LexicalDocument::new(id_str.clone(), title, body),
            metadata: HybridDocMetadata::new(id_str, source_kind, timestamp_ms),
        }
    }

    pub fn with_tags(mut self, tags: Vec<String>) -> Self {
        self.lexical.tags_text = tags.join(" ");
        self.metadata = self.metadata.with_tags(tags);
        self
    }

    pub fn with_entities(mut self, entity_ids: Vec<String>, entity_names: &str) -> Self {
        self.lexical.entities_text = entity_names.to_owned();
        self.metadata = self.metadata.with_entities(entity_ids);
        self
    }

    pub fn with_importance(mut self, importance: f64) -> Self {
        self.metadata = self.metadata.with_importance(importance);
        self
    }
}

/// Named retrieval channel participating in Reciprocal Rank Fusion (RRF).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedChannelList {
    pub channel_name: String,
    pub weight: f64,
    /// Ordered `(doc_id, raw_channel_score)` items from rank 1 (`index 0`) downward.
    pub items: Vec<(String, f64)>,
}

/// Provenance trace showing a single channel's contribution to an RRF-fused candidate.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelRankAttribution {
    pub channel_name: String,
    /// 1-based rank inside this channel.
    pub rank: usize,
    pub raw_score: f64,
    pub rrf_contribution: f64,
}

/// Fused candidate produced by `reciprocal_rank_fusion`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RrfFusedCandidate {
    pub doc_id: String,
    pub rrf_score: f64,
    pub attributions: Vec<ChannelRankAttribution>,
}

/// Executes weighted Reciprocal Rank Fusion:
/// `RRF(d) = sum_{c} weight_c / (k_rrf + rank_c(d))` where `rank_c(d) >= 1`.
pub fn reciprocal_rank_fusion(
    channels: &[RankedChannelList],
    k_rrf: f64,
) -> Vec<RrfFusedCandidate> {
    let k = k_rrf.max(1.0);
    let mut fused: BTreeMap<String, (f64, Vec<ChannelRankAttribution>)> = BTreeMap::new();

    for ch in channels {
        if ch.weight <= 0.0 {
            continue;
        }
        let mut seen_in_channel = BTreeSet::new();
        let mut rank_1based = 0usize;
        for (doc_id, raw_score) in &ch.items {
            if !seen_in_channel.insert(doc_id.clone()) {
                continue;
            }
            rank_1based += 1;
            let contrib = ch.weight / (k + rank_1based as f64);
            let entry = fused
                .entry(doc_id.clone())
                .or_insert_with(|| (0.0, Vec::new()));
            entry.0 += contrib;
            entry.1.push(ChannelRankAttribution {
                channel_name: ch.channel_name.clone(),
                rank: rank_1based,
                raw_score: *raw_score,
                rrf_contribution: contrib,
            });
        }
    }

    let mut out: Vec<RrfFusedCandidate> = fused
        .into_iter()
        .map(|(doc_id, (rrf_score, attributions))| RrfFusedCandidate {
            doc_id,
            rrf_score,
            attributions,
        })
        .collect();

    out.sort_by(|a, b| {
        b.rrf_score
            .total_cmp(&a.rrf_score)
            .then_with(|| a.doc_id.cmp(&b.doc_id))
    });
    out
}

/// Query configuration for `HybridMemoryRetriever::retrieve`.
#[derive(Debug, Clone)]
pub struct HybridSearchRequest {
    pub query_text: String,
    pub custom_query_vector: Option<Vec<f32>>,
    pub filter: FilterExpr,
    /// Optional external graph-channel ranked scores (e.g., from Graphiti Personalized PageRank).
    pub graph_channel_scores: Vec<(String, f64)>,
    pub lexical_weight: f64,
    pub vector_weight: f64,
    pub graph_weight: f64,
    pub rrf_k: f64,
    /// Candidate pool size fetched from each underlying index before RRF + MMR reranking.
    pub candidate_pool_k: usize,
    /// MMR relevance-vs-diversity trade-off `lambda` in `[0.0, 1.0]` (`1.0` = pure relevance, `0.65` = balanced diversity).
    pub mmr_lambda: f64,
    pub top_k: usize,
}

impl HybridSearchRequest {
    pub fn new(query_text: impl Into<String>, top_k: usize) -> Self {
        let k = top_k.max(1);
        Self {
            query_text: query_text.into(),
            custom_query_vector: None,
            filter: FilterExpr::AlwaysTrue,
            graph_channel_scores: Vec::new(),
            lexical_weight: 1.0,
            vector_weight: 1.0,
            graph_weight: 0.85,
            rrf_k: 60.0,
            candidate_pool_k: (k * 4).max(24),
            mmr_lambda: 0.70,
            top_k: k,
        }
    }

    pub fn with_filter(mut self, filter: FilterExpr) -> Self {
        self.filter = filter.optimize();
        self
    }

    pub fn with_mmr_lambda(mut self, lambda: f64) -> Self {
        self.mmr_lambda = lambda.clamp(0.0, 1.0);
        self
    }

    pub fn with_graph_scores(mut self, scores: Vec<(String, f64)>) -> Self {
        self.graph_channel_scores = scores;
        self
    }
}

/// Final diversified hit returned by `HybridMemoryRetriever::retrieve`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridSearchHit {
    pub document: HybridMemoryDocument,
    pub mmr_score: f64,
    pub normalized_relevance: f64,
    pub max_redundancy_penalty: f64,
    pub rrf_score: f64,
    pub channel_attributions: Vec<ChannelRankAttribution>,
}

/// End-to-end Pure-Rust Hybrid Retrieval Engine uniting BM25F + Jieba + Char-Ngram lexical search,
/// INT8-quantized HNSW dense retrieval, Metadata Filter AST, Reciprocal Rank Fusion (RRF), and
/// Maximal Marginal Relevance (MMR) diversity reranking.
pub struct HybridMemoryRetriever {
    index_name: String,
    documents: BTreeMap<String, HybridMemoryDocument>,
    lexical_index: Bm25fLexicalIndex,
    vector_index: HnswQuantizedIndex,
    embedder: Box<dyn TextEmbedder>,
}

impl HybridMemoryRetriever {
    pub fn new(
        index_name: impl Into<String>,
        bm25_config: Bm25fConfig,
        hnsw_config: HnswConfig,
        embedder: Box<dyn TextEmbedder>,
    ) -> Result<Self, CognitiveMemoryError> {
        if hnsw_config.dimension != embedder.dimension() {
            return Err(CognitiveMemoryError::Validation(format!(
                "HNSW dimension ({}) does not match embedder dimension ({})",
                hnsw_config.dimension,
                embedder.dimension()
            )));
        }
        Ok(Self {
            index_name: index_name.into(),
            documents: BTreeMap::new(),
            lexical_index: Bm25fLexicalIndex::new(bm25_config),
            vector_index: HnswQuantizedIndex::new(hnsw_config),
            embedder,
        })
    }

    /// Creates a ready-to-use default hybrid retriever with 128-d multilingual feature-hash embeddings
    /// and Cosine INT8 HNSW + BM25F Jieba indexing.
    pub fn with_defaults(index_name: impl Into<String>, dimension: usize) -> Result<Self, CognitiveMemoryError> {
        let dim = dimension.max(32);
        let embedder = Box::new(MultilingualFeatureHashEmbedder::with_dimension(dim));
        let hnsw_cfg = HnswConfig::new(dim, VectorMetric::Cosine);
        Self::new(index_name, Bm25fConfig::default(), hnsw_cfg, embedder)
    }

    pub fn document_count(&self) -> usize {
        self.documents.len()
    }

    pub fn get_document(&self, doc_id: &str) -> Option<&HybridMemoryDocument> {
        self.documents.get(doc_id)
    }

    pub fn lexical_index(&self) -> &Bm25fLexicalIndex {
        &self.lexical_index
    }

    pub fn vector_index(&self) -> &HnswQuantizedIndex {
        &self.vector_index
    }

    /// Indexes or updates a document across both BM25F lexical postings and INT8 HNSW vector graph.
    pub fn upsert_document(
        &mut self,
        doc: HybridMemoryDocument,
        explicit_embedding: Option<&[f32]>,
    ) -> Result<(), CognitiveMemoryError> {
        let owned_emb;
        let vec_slice = match explicit_embedding {
            Some(v) => v,
            None => {
                let text = format!(
                    "{}\n{}\n{}\n{}",
                    doc.lexical.title,
                    doc.lexical.body,
                    doc.lexical.tags_text,
                    doc.lexical.entities_text
                );
                owned_emb = self.embedder.embed_text(&text);
                &owned_emb
            }
        };

        self.lexical_index.upsert_document(&doc.lexical);
        self.vector_index.upsert(doc.metadata.doc_id.clone(), vec_slice)?;
        self.documents.insert(doc.metadata.doc_id.clone(), doc);
        Ok(())
    }

    /// Removes `doc_id` from document store, BM25F postings, and HNSW active nodes.
    pub fn remove_document(&mut self, doc_id: &str) -> bool {
        let existed = self.documents.remove(doc_id).is_some();
        self.lexical_index.remove_document(doc_id);
        self.vector_index.remove(doc_id);
        existed
    }

    /// Executes filtered hybrid retrieval:
    /// 1) Pre-evaluates `FilterExpr` to build an allowed candidate bitset/set when restrictive,
    /// 2) Queries `Bm25fLexicalIndex` (Jieba + char n-grams + phrase proximity),
    /// 3) Queries `HnswQuantizedIndex` (asymmetric `f32`-to-`INT8` graph search),
    /// 4) Fuses lexical, vector, and optional Graphiti PPR channels via weighted RRF,
    /// 5) Reranks fused candidates via Maximal Marginal Relevance (MMR) to suppress near-duplicates.
    pub fn retrieve(
        &self,
        request: &HybridSearchRequest,
    ) -> Result<Vec<HybridSearchHit>, CognitiveMemoryError> {
        if self.documents.is_empty() || request.top_k == 0 {
            return Ok(Vec::new());
        }

        let allowed_set: Option<BTreeSet<String>> = if matches!(request.filter, FilterExpr::AlwaysTrue) {
            None
        } else {
            let matching: BTreeSet<String> = self
                .documents
                .iter()
                .filter(|(_, doc)| request.filter.matches(&doc.metadata))
                .map(|(id, _)| id.clone())
                .collect();
            if matching.is_empty() {
                return Ok(Vec::new());
            }
            Some(matching)
        };

        let pool_k = request.candidate_pool_k.max(request.top_k * 2);
        let mut channels = Vec::new();

        // Channel 1: BM25F + Jieba CJK + Char N-gram Lexical Channel
        if request.lexical_weight > 0.0 && !request.query_text.trim().is_empty() {
            let lex_hits = self
                .lexical_index
                .search(&request.query_text, allowed_set.as_ref(), pool_k);
            channels.push(RankedChannelList {
                channel_name: "bm25f_lexical".to_owned(),
                weight: request.lexical_weight,
                items: lex_hits
                    .into_iter()
                    .map(|h| (h.doc_id, h.total_score))
                    .collect(),
            });
        }

        // Channel 2: Pure-Rust HNSW + INT8 Vector Channel
        if request.vector_weight > 0.0 {
            let query_vec = match &request.custom_query_vector {
                Some(v) => v.clone(),
                None => self.embedder.embed_text(&request.query_text),
            };
            let vec_hits = self.vector_index.search(
                &query_vec,
                pool_k,
                Some(pool_k * 2),
                allowed_set.as_ref(),
            )?;
            channels.push(RankedChannelList {
                channel_name: "hnsw_int8_vector".to_owned(),
                weight: request.vector_weight,
                items: vec_hits
                    .into_iter()
                    .map(|h| (h.doc_id, h.similarity))
                    .collect(),
            });
        }

        // Channel 3: Optional Graphiti PPR Multi-Hop Graph Channel
        if request.graph_weight > 0.0 && !request.graph_channel_scores.is_empty() {
            let mut graph_items: Vec<(String, f64)> = request
                .graph_channel_scores
                .iter()
                .filter(|(id, _)| {
                    self.documents.contains_key(id)
                        && allowed_set.as_ref().is_none_or(|set| set.contains(id))
                })
                .cloned()
                .collect();
            graph_items.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            channels.push(RankedChannelList {
                channel_name: "graphiti_ppr".to_owned(),
                weight: request.graph_weight,
                items: graph_items,
            });
        }

        let mut rrf_candidates = reciprocal_rank_fusion(&channels, request.rrf_k);
        // Fallback when query_text is empty (pure metadata filter query): rank by importance & recency
        if rrf_candidates.is_empty() && request.query_text.trim().is_empty() {
            let mut filtered_docs: Vec<&HybridMemoryDocument> = self
                .documents
                .values()
                .filter(|d| allowed_set.as_ref().is_none_or(|s| s.contains(&d.metadata.doc_id)))
                .collect();
            filtered_docs.sort_by(|a, b| {
                b.metadata
                    .importance
                    .total_cmp(&a.metadata.importance)
                    .then_with(|| b.metadata.timestamp_ms.cmp(&a.metadata.timestamp_ms))
            });
            rrf_candidates = filtered_docs
                .into_iter()
                .take(pool_k)
                .enumerate()
                .map(|(idx, d)| RrfFusedCandidate {
                    doc_id: d.metadata.doc_id.clone(),
                    rrf_score: 1.0 / (request.rrf_k + (idx + 1) as f64),
                    attributions: vec![ChannelRankAttribution {
                        channel_name: "metadata_filter".to_owned(),
                        rank: idx + 1,
                        raw_score: d.metadata.importance,
                        rrf_contribution: 1.0 / (request.rrf_k + (idx + 1) as f64),
                    }],
                })
                .collect();
        }

        rrf_candidates.truncate(pool_k);
        Ok(self.mmr_diversify(rrf_candidates, request.mmr_lambda, request.top_k))
    }

    /// Maximal Marginal Relevance (MMR) greedy selection:
    /// `MMR(d) = lambda * norm_rel(d) - (1 - lambda) * max_{s in S} inter_doc_similarity(d, s)`.
    fn mmr_diversify(
        &self,
        candidates: Vec<RrfFusedCandidate>,
        lambda: f64,
        top_k: usize,
    ) -> Vec<HybridSearchHit> {
        if candidates.is_empty() || top_k == 0 {
            return Vec::new();
        }
        let max_rrf = candidates
            .iter()
            .map(|c| c.rrf_score)
            .fold(0.0_f64, f64::max)
            .max(1e-12);

        let mut remaining: Vec<(RrfFusedCandidate, f64)> = candidates
            .into_iter()
            .filter(|c| self.documents.contains_key(&c.doc_id))
            .map(|c| {
                let norm_rel = (c.rrf_score / max_rrf).clamp(0.0, 1.0);
                (c, norm_rel)
            })
            .collect();

        let mut selected: Vec<HybridSearchHit> = Vec::with_capacity(top_k.min(remaining.len()));

        while selected.len() < top_k && !remaining.is_empty() {
            let mut best_idx = 0usize;
            let mut best_mmr = f64::NEG_INFINITY;
            let mut best_redundancy = 0.0_f64;

            for (idx, (cand, norm_rel)) in remaining.iter().enumerate() {
                let max_sim = if selected.is_empty() || (1.0 - lambda) <= 1e-9 {
                    0.0
                } else {
                    selected
                        .iter()
                        .map(|sel| {
                            self.inter_document_similarity(&cand.doc_id, &sel.document.metadata.doc_id)
                        })
                        .fold(0.0_f64, f64::max)
                };
                let mmr = lambda * (*norm_rel) - (1.0 - lambda) * max_sim;
                if mmr > best_mmr + 1e-12 {
                    best_mmr = mmr;
                    best_idx = idx;
                    best_redundancy = max_sim;
                }
            }

            let (winner, norm_rel) = remaining.remove(best_idx);
            if let Some(doc) = self.documents.get(&winner.doc_id).cloned() {
                selected.push(HybridSearchHit {
                    document: doc,
                    mmr_score: best_mmr,
                    normalized_relevance: norm_rel,
                    max_redundancy_penalty: best_redundancy,
                    rrf_score: winner.rrf_score,
                    channel_attributions: winner.attributions,
                });
            }
        }
        selected
    }

    /// Blends INT8 quantized vector cosine similarity (60%) with Jieba token Jaccard overlap (40%)
    /// to accurately detect both semantic paraphrases and lexical near-duplicates during MMR.
    fn inter_document_similarity(&self, doc_a: &str, doc_b: &str) -> f64 {
        if doc_a == doc_b {
            return 1.0;
        }
        let vec_sim = match (
            self.vector_index.quantized_vector_for(doc_a),
            self.vector_index.quantized_vector_for(doc_b),
        ) {
            (Some(qa), Some(qb)) => {
                let cos_dist = qa.symmetric_distance(qb, VectorMetric::Cosine);
                (1.0 - f64::from(cos_dist)).clamp(0.0, 1.0)
            }
            _ => 0.0,
        };

        let jaccard_sim = match (
            self.lexical_index.document_terms(doc_a),
            self.lexical_index.document_terms(doc_b),
        ) {
            (Some(ta), Some(tb)) if !ta.is_empty() && !tb.is_empty() => {
                let inter = ta.intersection(tb).count();
                let union = ta.union(tb).count();
                if union == 0 {
                    0.0
                } else {
                    inter as f64 / union as f64
                }
            }
            _ => 0.0,
        };

        (0.60 * vec_sim + 0.40 * jaccard_sim).clamp(0.0, 1.0)
    }

    /// Atomically persists documents, BM25F inverted postings, and binary INT8 HNSW vector blobs
    /// into SQLite.
    pub fn save_to_sqlite(&self, conn: &mut Connection) -> Result<(), CognitiveMemoryError> {
        conn.execute_batch(HYBRID_DOCS_DDL)?;
        {
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute("DELETE FROM cm_hybrid_documents", [])?;
            for doc in self.documents.values() {
                let meta_json = serde_json::to_string(&doc.metadata)?;
                tx.execute(
                    r#"
                    INSERT INTO cm_hybrid_documents (
                        doc_id, title, body, tags_text, entities_text, metadata_json
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
                    "#,
                    params![
                        doc.lexical.doc_id,
                        doc.lexical.title,
                        doc.lexical.body,
                        doc.lexical.tags_text,
                        doc.lexical.entities_text,
                        meta_json,
                    ],
                )?;
            }
            tx.commit()?;
        }
        self.lexical_index.save_to_sqlite(conn, &self.index_name)?;
        self.vector_index.save_to_sqlite(conn, &self.index_name)?;
        Ok(())
    }

    /// Rehydrates a persisted `HybridMemoryRetriever` (including binary HNSW + INT8 blobs and BM25F postings)
    /// from SQLite.
    pub fn load_from_sqlite(
        conn: &Connection,
        index_name: impl Into<String>,
        embedder: Box<dyn TextEmbedder>,
    ) -> Result<Self, CognitiveMemoryError> {
        let name = index_name.into();
        conn.execute_batch(HYBRID_DOCS_DDL)?;

        let mut documents = BTreeMap::new();
        {
            let mut stmt = conn.prepare(
                r#"
                SELECT doc_id, title, body, tags_text, entities_text, metadata_json
                FROM cm_hybrid_documents
                "#,
            )?;
            let rows = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, String>(5)?,
                ))
            })?;
            for item in rows {
                let (doc_id, title, body, tags_text, entities_text, meta_json) = item?;
                let metadata: HybridDocMetadata = serde_json::from_str(&meta_json)?;
                documents.insert(
                    doc_id.clone(),
                    HybridMemoryDocument {
                        lexical: LexicalDocument {
                            doc_id,
                            title,
                            body,
                            tags_text,
                            entities_text,
                        },
                        metadata,
                    },
                );
            }
        }

        let lexical_index = Bm25fLexicalIndex::load_from_sqlite(conn, &name)?
            .unwrap_or_default();
        let vector_index = match HnswQuantizedIndex::load_from_sqlite(conn, &name)? {
            Some(idx) => idx,
            None => HnswQuantizedIndex::new(HnswConfig::new(
                embedder.dimension(),
                VectorMetric::Cosine,
            )),
        };

        Ok(Self {
            index_name: name,
            documents,
            lexical_index,
            vector_index,
            embedder,
        })
    }
}
