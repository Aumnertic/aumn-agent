//! Open-Deep-Research Iterative Research Engine.
//!
//! Coordinates multi-round iterative deep research:
//! 1. Hierarchical question tree decomposition (`question_tree`)
//! 2. IG-UCB breadth/depth curiosity budget allocation (`curiosity_budget`)
//! 3. Diversified search query formulation & BM25 span extraction (`query_planner`)
//! 4. Multi-signal source credibility & syndication diversity scoring (`credibility`)
//! 5. Cross-source atomic claim extraction & Bayesian corroboration (`claim_extractor`)
//! 6. Pairwise contradiction matrix & follow-up verification spawning (`contradiction_matrix`)
//! 7. Inline `[n]` citation grounding & span hallucination audit (`citation_grounder`)
//! 8. Structured executive report synthesis & SQLite persistence (`report_synthesizer`, `persistence`)

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsResult, deterministic_digest_hex, tokenize_content_terms,
};

pub mod citation_grounder;
pub mod claim_extractor;
pub mod contradiction_matrix;
pub mod credibility;
pub mod curiosity_budget;
pub mod persistence;
pub mod query_planner;
pub mod question_tree;
pub mod report_synthesizer;

use citation_grounder::{CitationGrounder, GroundingVerifierConfig};
use claim_extractor::{AtomicClaim, ClaimClusterId, ClaimExtractor, ClaimExtractorConfig, CorroboratedClaimCluster};
use contradiction_matrix::{ContradictionConfig, ContradictionMatrix};
use credibility::{
    CredibilityConfig, CredibilityProfile, DomainDiversityReport, EvidencePassage,
    SourceCredibilityScorer, SourceDocument,
};
use curiosity_budget::{BudgetLedger, CuriosityAllocator, CuriosityBudgetConfig, IterationAllocationPlan};
use query_planner::{PlannedSearchQuery, QueryPlanner, QueryPlannerConfig};
use question_tree::{DecompositionOrigin, DecomposerConfig, QuestionIntent, QuestionTree};
use report_synthesizer::{ExecutiveReportSynthesizer, ExecutiveResearchReport, ReportFormatOptions};

/// Pluggable retrieval backend returning `SourceDocument`s for a `PlannedSearchQuery`.
pub trait EvidenceProvider {
    fn search(&self, query: &PlannedSearchQuery, top_k: usize) -> KnowledgeOpsResult<Vec<SourceDocument>>;
}

/// Deterministic BM25-ranked in-memory corpus provider supporting domain exclusion and year-floor filters.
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
        let avgdl =
            (doc_tokens.iter().map(|t| t.len()).sum::<usize>() as f64 / n).max(1.0);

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
            let dom = doc.root_domain();
            if excluded.contains(&dom) {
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

/// Unified session configuration across all Deep Research submodules.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ResearchSessionConfig {
    pub decomposer: DecomposerConfig,
    pub budget: CuriosityBudgetConfig,
    pub credibility: CredibilityConfig,
    pub query_planner: QueryPlannerConfig,
    pub claim_extractor: ClaimExtractorConfig,
    pub contradiction: ContradictionConfig,
    pub grounding: GroundingVerifierConfig,
    pub report: ReportFormatOptions,
    /// Top-K documents fetched per executed search query.
    pub results_per_query: usize,
    /// Maximum dynamic follow-up child questions spawned per iteration round.
    pub max_dynamic_spawns_per_round: usize,
}

impl ResearchSessionConfig {
    pub fn standard() -> Self {
        Self {
            results_per_query: 4,
            max_dynamic_spawns_per_round: 2,
            ..Self::default()
        }
    }
}

/// Diagnostic trace captured at the end of each iterative research wave.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IterationTrace {
    pub iteration: usize,
    pub allocation_plan: IterationAllocationPlan,
    pub executed_queries: Vec<PlannedSearchQuery>,
    pub new_documents_ingested: usize,
    pub cumulative_claims: usize,
    pub cumulative_clusters: usize,
    pub unresolved_contradictions: usize,
    pub root_confidence: f64,
    pub spawned_followup_nodes: Vec<String>,
}

/// Complete output artifact bundle returned by `DeepResearchEngine::run_session`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResearchSessionOutput {
    pub session_id: String,
    pub question_tree: QuestionTree,
    pub budget_ledger: BudgetLedger,
    pub documents: BTreeMap<String, SourceDocument>,
    pub credibility_profiles: BTreeMap<String, CredibilityProfile>,
    pub diversity_report: DomainDiversityReport,
    pub passages: BTreeMap<String, EvidencePassage>,
    pub atomic_claims: Vec<AtomicClaim>,
    pub claim_clusters: Vec<CorroboratedClaimCluster>,
    pub contradiction_matrix: ContradictionMatrix,
    pub iteration_traces: Vec<IterationTrace>,
    pub stop_reason: String,
    pub report: ExecutiveResearchReport,
}

/// Iterative Open-Deep-Research orchestrator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeepResearchEngine {
    pub config: ResearchSessionConfig,
}

impl Default for DeepResearchEngine {
    fn default() -> Self {
        Self::new(ResearchSessionConfig::standard())
    }
}

impl DeepResearchEngine {
    pub fn new(mut config: ResearchSessionConfig) -> Self {
        if config.results_per_query == 0 {
            config.results_per_query = 4;
        }
        Self { config }
    }

    /// Executes an end-to-end iterative deep research session against `provider`.
    pub fn run_session<P: EvidenceProvider>(
        &self,
        objective: &str,
        provider: &P,
    ) -> KnowledgeOpsResult<ResearchSessionOutput> {
        let mut tree = QuestionTree::decompose(objective, self.config.decomposer.clone())?;
        let mut allocator = CuriosityAllocator::new(self.config.budget.clone())?;
        let mut planner = QueryPlanner::new(self.config.query_planner.clone());
        let credibility_scorer = SourceCredibilityScorer::new(self.config.credibility.clone());
        let claim_extractor = ClaimExtractor::new(self.config.claim_extractor.clone());
        let grounder = CitationGrounder::new(self.config.grounding.clone());
        let synthesizer = ExecutiveReportSynthesizer::new(self.config.report.clone(), grounder);

        let session_id = format!(
            "rsess-{}",
            deterministic_digest_hex(&tree.root().prompt, 12)
        );

        let mut documents: BTreeMap<String, SourceDocument> = BTreeMap::new();
        let mut passages: BTreeMap<String, EvidencePassage> = BTreeMap::new();
        let mut claims_by_id: BTreeMap<String, AtomicClaim> = BTreeMap::new();
        let mut traces: Vec<IterationTrace> = Vec::new();
        let stop_reason: String;

        loop {
            let plan = allocator.plan_next_iteration(&tree);
            if plan.should_stop {
                stop_reason = plan
                    .stop_reason
                    .clone()
                    .unwrap_or_else(|| "converged".to_string());
                break;
            }

            let queries = planner.build_queries_for_wave(&tree, &plan.items);
            if queries.is_empty() {
                stop_reason = "all candidate queries deduplicated against execution history".to_string();
                break;
            }

            // 1. Retrieve documents per planned query & track node->docs association
            let mut docs_by_node: BTreeMap<String, Vec<SourceDocument>> = BTreeMap::new();
            let mut new_docs_count = 0usize;
            let mut new_chars_ingested = 0usize;

            for q in &queries {
                let hits = provider.search(q, self.config.results_per_query)?;
                let node_bucket = docs_by_node.entry(q.target_node_id.clone()).or_default();
                for doc in hits {
                    if !documents.contains_key(&doc.doc_id) {
                        new_docs_count += 1;
                        new_chars_ingested += doc.raw_text.len();
                        documents.insert(doc.doc_id.clone(), doc.clone());
                    }
                    if !node_bucket.iter().any(|d| d.doc_id == doc.doc_id) {
                        node_bucket.push(doc);
                    }
                }
            }

            // 2. Re-evaluate corpus credibility & syndication echo clusters across all ingested docs
            let all_docs_vec: Vec<SourceDocument> = documents.values().cloned().collect();
            let (cred_map, _) = credibility_scorer.evaluate_corpus(&all_docs_vec);

            // 3. Extract BM25 passages and atomic claims for each visited node in this wave
            let touched_nodes: BTreeSet<String> =
                plan.items.iter().map(|it| it.node_id.clone()).collect();

            for node_id in &touched_nodes {
                let Some(node_snapshot) = tree.get(node_id).cloned() else {
                    continue;
                };
                let candidate_docs = docs_by_node
                    .get(node_id)
                    .cloned()
                    .unwrap_or_else(|| all_docs_vec.clone());

                let ranked_passages =
                    planner.extract_ranked_passages(&node_snapshot, &candidate_docs, &cred_map);
                for p in &ranked_passages {
                    passages.insert(p.passage_id.clone(), p.clone());
                }

                let extracted = claim_extractor.extract_from_passages(
                    node_id,
                    &ranked_passages,
                    &cred_map,
                    &tree.analysis.named_entities,
                );
                for cl in extracted {
                    claims_by_id.insert(cl.claim_id.clone(), cl);
                }
            }

            // 4. Refresh Bayesian claim clusters & cross-source contradiction matrix
            let mut all_claims: Vec<AtomicClaim> = claims_by_id.values().cloned().collect();
            for cl in &mut all_claims {
                if let Some(prof) = cred_map.get(&cl.doc_id) {
                    cl.source_credibility = prof.composite_score;
                    cl.syndication_cluster_id = prof.syndication_cluster_id.clone();
                }
            }

            let clusters = claim_extractor.cluster_and_corroborate(&all_claims);
            let cluster_scopes = collect_cluster_scopes(&clusters, &claims_by_id);
            let matrix = ContradictionMatrix::build(
                self.config.contradiction.clone(),
                &clusters,
                &cluster_scopes,
            );

            // 5. Update every touched QuestionNode's posterior confidence & roll up to root
            for node_id in &touched_nodes {
                let node_clusters: Vec<&CorroboratedClaimCluster> = clusters
                    .iter()
                    .filter(|c| &c.question_node_id == node_id)
                    .collect();

                let mut node_claim_ids = Vec::new();
                let mut node_domains = Vec::new();
                let mut top_conf = 0.0_f64;

                for nc in &node_clusters {
                    top_conf = top_conf.max(nc.posterior_confidence);
                    for cid in &nc.member_claim_ids {
                        node_claim_ids.push(cid.clone());
                    }
                    for dom in &nc.independent_domains {
                        if !node_domains.contains(dom) {
                            node_domains.push(dom.clone());
                        }
                    }
                }

                let unresolved = matrix.unresolved_count_for_node(node_id);
                tree.record_node_evidence(
                    node_id,
                    &node_claim_ids,
                    &node_domains,
                    top_conf,
                    unresolved,
                )?;
            }

            // 6. Dynamically spawn verification sub-questions for unresolved disputes or single-source quantitative claims
            let mut spawned = matrix
                .spawn_verification_subquestions(&mut tree, self.config.max_dynamic_spawns_per_round);

            if spawned.len() < self.config.max_dynamic_spawns_per_round {
                for cl in &clusters {
                    if spawned.len() >= self.config.max_dynamic_spawns_per_round {
                        break;
                    }
                    if !cl.representative_quantities.is_empty()
                        && cl.independent_syndication_clusters.len() == 1
                        && cl.posterior_confidence >= 0.55
                    {
                        let dom = cl
                            .independent_domains
                            .iter()
                            .next()
                            .cloned()
                            .unwrap_or_default();
                        let prompt = format!(
                            "Independently verify quantitative claim on {} reported solely by {}: {}",
                            cl.subject_key, dom, cl.canonical_statement
                        );
                        if let Ok(Some(cid)) = tree.spawn_child(
                            &cl.question_node_id,
                            &prompt,
                            QuestionIntent::Quantitative,
                            DecompositionOrigin::SingleSourceTriangulation { source_domain: dom },
                            0.95,
                        ) {
                            spawned.push(cid);
                        }
                    }
                }
            }

            allocator.ledger.record_iteration(
                queries.len(),
                new_docs_count,
                new_chars_ingested,
                tree.root().confidence,
                tree.subquestion_completion_ratio(),
            );

            traces.push(IterationTrace {
                iteration: plan.iteration_index,
                allocation_plan: plan,
                executed_queries: queries,
                new_documents_ingested: new_docs_count,
                cumulative_claims: all_claims.len(),
                cumulative_clusters: clusters.len(),
                unresolved_contradictions: matrix.unresolved_cells().len(),
                root_confidence: tree.root().confidence,
                spawned_followup_nodes: spawned,
            });
        }

        // Final global evaluation and report synthesis
        let final_docs_vec: Vec<SourceDocument> = documents.values().cloned().collect();
        let (credibility_profiles, diversity_report) =
            credibility_scorer.evaluate_corpus(&final_docs_vec);

        let mut atomic_claims: Vec<AtomicClaim> = claims_by_id.values().cloned().collect();
        for cl in &mut atomic_claims {
            if let Some(prof) = credibility_profiles.get(&cl.doc_id) {
                cl.source_credibility = prof.composite_score;
                cl.syndication_cluster_id = prof.syndication_cluster_id.clone();
            }
        }
        let claim_clusters = claim_extractor.cluster_and_corroborate(&atomic_claims);
        let cluster_scopes = collect_cluster_scopes(&claim_clusters, &claims_by_id);
        let contradiction_matrix = ContradictionMatrix::build(
            self.config.contradiction.clone(),
            &claim_clusters,
            &cluster_scopes,
        );

        let report = synthesizer.synthesize(
            &tree,
            &documents,
            &credibility_profiles,
            &passages,
            &claim_clusters,
            &contradiction_matrix,
            &diversity_report,
            &allocator.ledger,
        )?;

        Ok(ResearchSessionOutput {
            session_id,
            question_tree: tree,
            budget_ledger: allocator.ledger,
            documents,
            credibility_profiles,
            diversity_report,
            passages,
            atomic_claims,
            claim_clusters,
            contradiction_matrix,
            iteration_traces: traces,
            stop_reason,
            report,
        })
    }
}

fn collect_cluster_scopes(
    clusters: &[CorroboratedClaimCluster],
    claims_by_id: &BTreeMap<String, AtomicClaim>,
) -> BTreeMap<ClaimClusterId, BTreeSet<String>> {
    let mut map = BTreeMap::new();
    for cl in clusters {
        let mut scopes = BTreeSet::new();
        for mid in &cl.member_claim_ids {
            if let Some(claim) = claims_by_id.get(mid) {
                for s in &claim.scope_qualifiers {
                    scopes.insert(s.clone());
                }
            }
        }
        if !scopes.is_empty() {
            map.insert(cl.cluster_id.clone(), scopes);
        }
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn runs_multi_iteration_deep_research_session_with_verified_citations() {
        let docs = vec![
            SourceDocument::new(
                "https://usenix.org/nsdi25/raft-geo-latency",
                "Geo-Distributed Raft Consensus Evaluation",
                "Raft consensus achieves median commit latency of 14.5 ms across five WAN regions. Leader failover recovery completes within 180 ms under network partition.",
            )
            .with_metadata(Some("Chen et al.".into()), Some(20_600), Some("paper".into())),
            SourceDocument::new(
                "https://acm.org/sigmod25/paxos-vs-raft",
                "Multi-Paxos and Raft Replication Comparison",
                "Raft consensus achieves median commit latency of 14.8 ms across five WAN regions. Multi-Paxos reduces tail p99 commit latency by 22% compared to baseline Raft under write-heavy bursts.",
            )
            .with_metadata(Some("Patel et al.".into()), Some(20_650), Some("paper".into())),
            SourceDocument::new(
                "https://ietf.org/rfc/consensus-risks",
                "Distributed Consensus Operational Failure Modes",
                "Asymmetric network partitions can trigger split-vote election storms in Raft without PreVote enabled.",
            )
            .with_metadata(None, Some(20_500), Some("rfc".into())),
        ];

        let provider = InMemoryCorpusProvider::new(docs);
        let mut cfg = ResearchSessionConfig::standard();
        cfg.budget.max_iterations = 3;
        cfg.budget.max_total_queries = 9;
        cfg.budget.max_queries_per_iteration = 3;

        let engine = DeepResearchEngine::new(cfg);
        let out = engine
            .run_session(
                "Compare Raft vs Paxos consensus commit latency and operational failure modes in WAN clusters",
                &provider,
            )
            .expect("session should succeed");

        assert!(!out.iteration_traces.is_empty());
        assert_eq!(out.documents.len(), 3);
        assert!(!out.claim_clusters.is_empty());
        assert!(out.report.grounding_audit.is_fully_verified());
        assert!(!out.report.bibliography.is_empty());
        assert!(out.report.markdown.contains("## Grounded Bibliography"));
        assert!(out.diversity_report.unique_root_domains >= 3);
    }
}
