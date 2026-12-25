//! Open-Deep-Research Iterative Research Engine (Core Discovery & Epistemic Graph).
//!
//! Provides hierarchical question tree decomposition, IG-UCB breadth/depth
//! curiosity budget allocation, multi-signal source credibility & domain
//! diversity scoring, adaptive BM25 query & passage planning, cross-source
//! atomic claim extraction with Bayesian corroboration, and pairwise
//! contradiction adjudication.

use std::collections::{BTreeMap, BTreeSet};

use crate::knowledge_ops::{KnowledgeOpsResult, tokenize_content_terms};

pub mod claim_extractor;
pub mod contradiction_matrix;
pub mod credibility;
pub mod curiosity_budget;
pub mod query_planner;
pub mod question_tree;

use credibility::SourceDocument;
use query_planner::PlannedSearchQuery;

/// Pluggable retrieval backend returning `SourceDocument`s for a `PlannedSearchQuery`.
pub trait EvidenceProvider {
    fn search(
        &self,
        query: &PlannedSearchQuery,
        top_k: usize,
    ) -> KnowledgeOpsResult<Vec<SourceDocument>>;
}

/// Deterministic BM25-ranked in-memory corpus provider supporting domain exclusion filters.
#[derive(Debug, Clone, Default)]
pub struct InMemoryCorpusProvider {
    documents: Vec<SourceDocument>,
}

impl InMemoryCorpusProvider {
    pub fn new(documents: Vec<SourceDocument>) -> Self {
        Self { documents }
    }

    pub fn add_document(&mut self, doc: SourceDocument) {
        self.documents.push(doc);
    }

    pub fn len(&self) -> usize {
        self.documents.len()
    }

    pub fn is_empty(&self) -> bool {
        self.documents.is_empty()
    }
}

impl EvidenceProvider for InMemoryCorpusProvider {
    fn search(
        &self,
        query: &PlannedSearchQuery,
        top_k: usize,
    ) -> KnowledgeOpsResult<Vec<SourceDocument>> {
        if self.documents.is_empty() || top_k == 0 {
            return Ok(Vec::new());
        }
        let q_terms = tokenize_content_terms(&query.query_string);
        if q_terms.is_empty() {
            return Ok(Vec::new());
        }

        let excluded: BTreeSet<String> = query
            .exclude_domains
            .iter()
            .map(|d| d.to_lowercase())
            .collect();

        let doc_tokens: Vec<Vec<String>> = self
            .documents
            .iter()
            .map(|d| tokenize_content_terms(&format!("{} {}", d.title, d.raw_text)))
            .collect();
        let n = self.documents.len() as f64;
        let avgdl = (doc_tokens.iter().map(|t| t.len()).sum::<usize>() as f64 / n).max(1.0);

        let mut df_map: BTreeMap<&str, usize> = BTreeMap::new();
        for qt in &q_terms {
            let df = doc_tokens
                .iter()
                .filter(|toks| toks.iter().any(|t| t == qt))
                .count();
            df_map.insert(qt.as_str(), df);
        }

        let mut scored: Vec<(f64, usize)> = Vec::new();
        for (idx, doc) in self.documents.iter().enumerate() {
            if excluded.contains(&doc.root_domain()) {
                continue;
            }
            let toks = &doc_tokens[idx];
            if toks.is_empty() {
                continue;
            }
            let dl = toks.len() as f64;
            let mut score = 0.0;
            for qt in &q_terms {
                let tf = toks.iter().filter(|&t| t == qt).count() as f64;
                if tf <= 0.0 {
                    continue;
                }
                let df = *df_map.get(qt.as_str()).unwrap_or(&0) as f64;
                let idf = (1.0 + (n - df + 0.5) / (df + 0.5)).ln();
                score += idf * ((tf * 2.5) / (tf + 1.5 * (0.25 + 0.75 * (dl / avgdl))));
            }
            if score > 0.0 {
                scored.push((score, idx));
            }
        }

        scored.sort_by(|a, b| b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal));
        Ok(scored
            .into_iter()
            .take(top_k)
            .map(|(_, idx)| self.documents[idx].clone())
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use claim_extractor::ClaimExtractor;
    use contradiction_matrix::{ContradictionConfig, ContradictionMatrix};
    use credibility::SourceCredibilityScorer;
    use curiosity_budget::{CuriosityAllocator, CuriosityBudgetConfig};
    use query_planner::QueryPlanner;
    use question_tree::{DecomposerConfig, QuestionTree};

    #[test]
    fn integrates_corpus_provider_credibility_claims_and_contradiction_matrix() {
        let provider = InMemoryCorpusProvider::new(vec![
            SourceDocument::new(
                "https://usenix.org/raft-wan",
                "Raft WAN Latency",
                "Raft achieves 14.5 ms median commit latency across five WAN regions.",
            ),
            SourceDocument::new(
                "https://acm.org/raft-wan-verify",
                "Independent Raft Replication Study",
                "Raft achieves 14.8 ms median commit latency across five WAN regions.",
            ),
        ]);

        let tree = QuestionTree::decompose(
            "Evaluate Raft median commit latency across WAN regions",
            DecomposerConfig::default(),
        )
        .expect("decompose");
        let allocator = CuriosityAllocator::new(CuriosityBudgetConfig::default()).expect("alloc");
        let plan = allocator.plan_next_iteration(&tree);
        let mut planner = QueryPlanner::default();
        let queries = planner.build_queries_for_wave(&tree, &plan.items);

        let hits = provider.search(&queries[0], 4).expect("search");
        assert_eq!(hits.len(), 2);

        let (cred_map, div) = SourceCredibilityScorer::default().evaluate_corpus(&hits);
        assert_eq!(div.unique_root_domains, 2);

        let node = tree.get(&queries[0].target_node_id).unwrap();
        let passages = planner.extract_ranked_passages(node, &hits, &cred_map);
        let extractor = ClaimExtractor::default();
        let claims = extractor.extract_from_passages(&node.id, &passages, &cred_map, &["Raft".into()]);
        let clusters = extractor.cluster_and_corroborate(&claims);
        assert!(!clusters.is_empty());

        let matrix = ContradictionMatrix::build(ContradictionConfig::default(), &clusters, &BTreeMap::new());
        assert_eq!(matrix.unresolved_cells().len(), 0);
    }
}
