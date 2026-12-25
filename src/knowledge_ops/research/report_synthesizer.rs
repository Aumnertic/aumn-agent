//! Structured Executive Report Synthesizer.
//!
//! Transforms a converged `QuestionTree`, `CorroboratedClaimCluster` set,
//! `ContradictionMatrix`, `DomainDiversityReport`, and `BudgetLedger` into a
//! structured, span-verified `ExecutiveResearchReport` with inline `[n]`
//! citations audited by `CitationGrounder`.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsError, KnowledgeOpsResult, safe_truncate_utf8,
    research::{
        citation_grounder::{
            CitationBibliography, CitationGrounder, GroundingVerificationReport,
        },
        claim_extractor::{CorroboratedClaimCluster, UnitFamily},
        contradiction_matrix::{ContradictionMatrix, ResolutionVerdict},
        credibility::{CredibilityProfile, DomainDiversityReport, EvidencePassage, SourceDocument},
        curiosity_budget::BudgetLedger,
        question_tree::{QuestionStatus, QuestionTree},
    },
};

/// Single prioritized finding in the executive briefing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct KeyFindingItem {
    pub cluster_id: String,
    pub question_node_id: String,
    pub subject: String,
    pub grounded_statement: String,
    pub confidence: f64,
    pub independent_source_count: usize,
    pub cited_indices: Vec<usize>,
}

/// Quantitative comparison row extracted across corroborated measurements.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuantitativeTableRow {
    pub entity: String,
    pub metric_label: String,
    pub formatted_value: String,
    pub confidence_pct: u8,
    pub citations: String,
}

/// Summary of a cross-source dispute surfaced to decision makers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DisputedClaimSummary {
    pub conflict_id: String,
    pub subject: String,
    pub position_a: String,
    pub position_b: String,
    pub verdict_label: String,
    pub rationale: String,
}

/// Formatting and strictness parameters for report synthesis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReportFormatOptions {
    pub max_key_findings: usize,
    pub min_finding_confidence: f64,
    pub include_quote_excerpts_in_bibliography: bool,
    pub max_quote_excerpt_chars: usize,
    /// When `true`, automatically prunes any line that fails `CitationGrounder` audit;
    /// if violations still remain after pruning, returns `KnowledgeOpsError::GroundingFailed`.
    pub enforce_strict_grounding: bool,
}

impl Default for ReportFormatOptions {
    fn default() -> Self {
        Self {
            max_key_findings: 14,
            min_finding_confidence: 0.45,
            include_quote_excerpts_in_bibliography: true,
            max_quote_excerpt_chars: 180,
            enforce_strict_grounding: true,
        }
    }
}

/// Final synthesized executive research briefing with inline `[n]` citations and verification audit.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutiveResearchReport {
    pub objective: String,
    pub overall_confidence: f64,
    pub subquestion_completion_ratio: f64,
    pub key_findings: Vec<KeyFindingItem>,
    pub quantitative_table: Vec<QuantitativeTableRow>,
    pub disputed_claims: Vec<DisputedClaimSummary>,
    pub open_knowledge_gaps: Vec<String>,
    pub bibliography: CitationBibliography,
    pub grounding_audit: GroundingVerificationReport,
    pub markdown: String,
}

/// Synthesizes verified executive reports from iterative research artifacts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ExecutiveReportSynthesizer {
    pub options: ReportFormatOptions,
    pub grounder: CitationGrounder,
}

impl ExecutiveReportSynthesizer {
    pub fn new(options: ReportFormatOptions, grounder: CitationGrounder) -> Self {
        Self { options, grounder }
    }

    #[allow(clippy::too_many_arguments)]
    pub fn synthesize(
        &self,
        tree: &QuestionTree,
        documents: &BTreeMap<String, SourceDocument>,
        credibility_map: &BTreeMap<String, CredibilityProfile>,
        passages: &BTreeMap<String, EvidencePassage>,
        clusters: &[CorroboratedClaimCluster],
        contradictions: &ContradictionMatrix,
        diversity: &DomainDiversityReport,
        ledger: &BudgetLedger,
    ) -> KnowledgeOpsResult<ExecutiveResearchReport> {
        let discounted_clusters = collect_discounted_cluster_ids(contradictions);

        // 1. Filter eligible clusters and register their verified passages in canonical order
        let mut eligible_clusters: Vec<&CorroboratedClaimCluster> = clusters
            .iter()
            .filter(|c| {
                c.posterior_confidence >= self.options.min_finding_confidence
                    && !discounted_clusters.contains(&c.cluster_id)
            })
            .collect();

        eligible_clusters.sort_by(|a, b| {
            b.posterior_confidence
                .partial_cmp(&a.posterior_confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let mut bibliography = CitationBibliography::new();
        for cluster in &eligible_clusters {
            for pid in &cluster.supporting_passage_ids {
                if let Some(passage) = passages.get(pid)
                    && let Some(doc) = documents.get(&passage.doc_id)
                {
                    let tier = credibility_map
                        .get(&doc.doc_id)
                        .map(|p| p.tier)
                        .unwrap_or(crate::knowledge_ops::research::credibility::DomainTier::TechnicalPractitioner);
                    let _ = bibliography.register_verified_passage(passage, doc, tier);
                }
            }
        }

        // Also register passages for clusters referenced in contradiction cells
        for cell in &contradictions.cells {
            for target_id in [&cell.cluster_a_id, &cell.cluster_b_id] {
                if let Some(cl) = clusters.iter().find(|c| &c.cluster_id == target_id) {
                    for pid in &cl.supporting_passage_ids {
                        if let Some(p) = passages.get(pid)
                            && let Some(doc) = documents.get(&p.doc_id)
                        {
                            let tier = credibility_map
                                .get(&doc.doc_id)
                                .map(|pr| pr.tier)
                                .unwrap_or(crate::knowledge_ops::research::credibility::DomainTier::TechnicalPractitioner);
                            let _ = bibliography.register_verified_passage(p, doc, tier);
                        }
                    }
                }
            }
        }

        // 2. Build grounded key findings
        let mut key_findings = Vec::new();
        for cluster in eligible_clusters.iter().take(self.options.max_key_findings) {
            let Some(grounded_stmt) = self.grounder.ground_cluster_statement(cluster, &bibliography)
            else {
                continue;
            };
            let (_, cited_indices) =
                crate::knowledge_ops::research::citation_grounder::extract_inline_citation_indices(
                    &grounded_stmt,
                );
            if cited_indices.is_empty() {
                continue;
            }
            key_findings.push(KeyFindingItem {
                cluster_id: cluster.cluster_id.clone(),
                question_node_id: cluster.question_node_id.clone(),
                subject: cluster.subject_key.clone(),
                grounded_statement: grounded_stmt,
                confidence: cluster.posterior_confidence,
                independent_source_count: cluster.independent_syndication_clusters.len(),
                cited_indices,
            });
        }

        // 3. Build quantitative comparison table rows
        let quantitative_table = build_quantitative_rows(&eligible_clusters, &bibliography);

        // 4. Summarize contradictions & adjudications
        let cluster_lookup: BTreeMap<&str, &CorroboratedClaimCluster> =
            clusters.iter().map(|c| (c.cluster_id.as_str(), c)).collect();
        let disputed_claims = build_dispute_summaries(contradictions, &cluster_lookup, &bibliography);

        // 5. Collect remaining unanswered knowledge gaps
        let open_knowledge_gaps: Vec<String> = tree
            .prioritized_knowledge_gaps()
            .into_iter()
            .take(6)
            .map(|n| {
                format!(
                    "{} (status: {:?}, current confidence: {:.0}%)",
                    n.prompt,
                    n.status,
                    n.confidence * 100.0
                )
            })
            .collect();

        // 6. Render Markdown briefing
        let raw_markdown = self.render_markdown(
            tree,
            &key_findings,
            &quantitative_table,
            &disputed_claims,
            &open_knowledge_gaps,
            diversity,
            ledger,
            &bibliography,
        );

        let final_markdown = if self.options.enforce_strict_grounding {
            self.grounder
                .prune_ungrounded_lines(&raw_markdown, &bibliography, documents)
        } else {
            raw_markdown
        };

        let grounding_audit =
            self.grounder
                .verify_markdown_report(&final_markdown, &bibliography, documents);

        if self.options.enforce_strict_grounding && !grounding_audit.is_fully_verified() {
            return Err(KnowledgeOpsError::GroundingFailed {
                violations: grounding_audit.ungrounded_sentences,
            });
        }

        Ok(ExecutiveResearchReport {
            objective: tree.root().prompt.clone(),
            overall_confidence: tree.root().confidence,
            subquestion_completion_ratio: tree.subquestion_completion_ratio(),
            key_findings,
            quantitative_table,
            disputed_claims,
            open_knowledge_gaps,
            bibliography,
            grounding_audit,
            markdown: final_markdown,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn render_markdown(
        &self,
        tree: &QuestionTree,
        findings: &[KeyFindingItem],
        quant_rows: &[QuantitativeTableRow],
        disputes: &[DisputedClaimSummary],
        gaps: &[String],
        diversity: &DomainDiversityReport,
        ledger: &BudgetLedger,
        bibliography: &CitationBibliography,
    ) -> String {
        let mut md = String::with_capacity(4096);
        let root = tree.root();

        let _ = writeln!(md, "# Executive Deep Research Briefing");
        let _ = writeln!(md);
        let _ = writeln!(md, "## Executive Summary");
        let _ = writeln!(md, "Research Objective: {}", root.prompt);
        let _ = writeln!(
            md,
            "Convergence Status: {:?} ({:.0}% overall confidence across {} unique domains).",
            root.status,
            root.confidence * 100.0,
            diversity.unique_root_domains
        );
        for top in findings.iter().take(3) {
            let _ = writeln!(md, "- {}", top.grounded_statement);
        }
        let _ = writeln!(md);

        let _ = writeln!(md, "## Corroborated Key Findings");
        for item in findings {
            let _ = writeln!(md, "- {}", item.grounded_statement);
        }
        let _ = writeln!(md);

        if !quant_rows.is_empty() {
            let _ = writeln!(md, "## Quantitative Evidence Matrix");
            let _ = writeln!(
                md,
                "| Subject | Metric Context | Measurement | Confidence | Sources |"
            );
            let _ = writeln!(md, "| :--- | :--- | :--- | :--- | :--- |");
            for row in quant_rows {
                let _ = writeln!(
                    md,
                    "| {} | {} | {} | {}% | {} |",
                    row.entity,
                    row.metric_label,
                    row.formatted_value,
                    row.confidence_pct,
                    row.citations
                );
            }
            let _ = writeln!(md);
        }

        if !disputes.is_empty() {
            let _ = writeln!(md, "## Cross-Source Contradictions & Adjudication");
            let _ = writeln!(
                md,
                "| Subject | Competing Claims | Verdict | Rationale |"
            );
            let _ = writeln!(md, "| :--- | :--- | :--- | :--- |");
            for d in disputes {
                let _ = writeln!(
                    md,
                    "| {} | {} vs. {} | {} | {} |",
                    d.subject, d.position_a, d.position_b, d.verdict_label, d.rationale
                );
            }
            let _ = writeln!(md);
        }

        let _ = writeln!(md, "## Open Questions & Knowledge Gaps");
        if gaps.is_empty() && root.status == QuestionStatus::Answered {
            let _ = writeln!(
                md,
                "- All decomposed sub-questions reached target corroboration thresholds."
            );
        } else {
            for g in gaps {
                let _ = writeln!(md, "- {g}");
            }
        }
        let _ = writeln!(md);

        let _ = writeln!(md, "## Methodology & Diversity Audit");
        let _ = writeln!(
            md,
            "- Iterations: {} | Queries executed: {} | Documents ingested: {} | Approx evidence tokens: {}",
            ledger.iterations_completed,
            ledger.queries_executed,
            ledger.documents_ingested,
            ledger.evidence_tokens_used
        );
        let _ = writeln!(
            md,
            "- Unique domains: {} | Independent syndication clusters: {} | Domain HHI: {:.3} | Effective diversity: {:.2}",
            diversity.unique_root_domains,
            diversity.independent_syndication_clusters,
            diversity.domain_hhi,
            diversity.effective_diversity_score
        );
        let _ = writeln!(md);

        let _ = writeln!(md, "## Grounded Bibliography");
        for entry in bibliography.entries() {
            let _ = writeln!(
                md,
                "- [{}] **{}** ({}, {:?}, credibility {:.2}) — {}",
                entry.index,
                entry.title,
                entry.root_domain,
                entry.tier,
                entry.credibility_score,
                entry.url
            );
            if self.options.include_quote_excerpts_in_bibliography {
                for span in entry.verified_spans.iter().take(2) {
                    let excerpt =
                        safe_truncate_utf8(&span.exact_quote, self.options.max_quote_excerpt_chars);
                    let _ = writeln!(
                        md,
                        "  - Span `{}..{}`: \"{}\"",
                        span.span.start_byte, span.span.end_byte, excerpt
                    );
                }
            }
        }

        md
    }
}

fn collect_discounted_cluster_ids(contradictions: &ContradictionMatrix) -> BTreeSet<String> {
    let mut discounted = BTreeSet::new();
    for cell in &contradictions.cells {
        if let ResolutionVerdict::OutlierDiscounted {
            ref preferred_cluster_id,
        } = cell.verdict
        {
            if preferred_cluster_id == &cell.cluster_a_id {
                discounted.insert(cell.cluster_b_id.clone());
            } else {
                discounted.insert(cell.cluster_a_id.clone());
            }
        }
    }
    discounted
}

fn build_quantitative_rows(
    clusters: &[&CorroboratedClaimCluster],
    bibliography: &CitationBibliography,
) -> Vec<QuantitativeTableRow> {
    let mut rows = Vec::new();
    for cluster in clusters {
        let citations = bibliography.format_cluster_citations(cluster);
        if citations.is_empty() {
            continue;
        }
        for q in cluster.representative_quantities.iter().take(2) {
            let metric_label = if q.metric_context.is_empty() {
                format!("{:?}", q.family)
            } else {
                q.metric_context
                    .iter()
                    .take(3)
                    .cloned()
                    .collect::<Vec<_>>()
                    .join(" ")
            };
            let formatted_value = match q.family {
                UnitFamily::CurrencyUsd => format!("USD {:.2}", q.raw_value),
                UnitFamily::Percentage => format!("{:.2}%", q.raw_value),
                _ if !q.raw_unit.is_empty() => format!("{} {}", q.raw_value, q.raw_unit),
                _ => format!("{}", q.raw_value),
            };
            rows.push(QuantitativeTableRow {
                entity: cluster.subject_key.clone(),
                metric_label,
                formatted_value,
                confidence_pct: (cluster.posterior_confidence * 100.0).round() as u8,
                citations: citations.clone(),
            });
            if rows.len() >= 12 {
                return rows;
            }
        }
    }
    rows
}

fn build_dispute_summaries(
    contradictions: &ContradictionMatrix,
    cluster_lookup: &BTreeMap<&str, &CorroboratedClaimCluster>,
    bibliography: &CitationBibliography,
) -> Vec<DisputedClaimSummary> {
    let mut out = Vec::new();
    for cell in contradictions.cells.iter().take(8) {
        let cit_a = cluster_lookup
            .get(cell.cluster_a_id.as_str())
            .map(|c| bibliography.format_cluster_citations(c))
            .unwrap_or_default();
        let cit_b = cluster_lookup
            .get(cell.cluster_b_id.as_str())
            .map(|c| bibliography.format_cluster_citations(c))
            .unwrap_or_default();

        let verdict_label = match &cell.verdict {
            ResolutionVerdict::OutlierDiscounted { .. } => "Outlier Discounted".to_string(),
            ResolutionVerdict::TemporalUpdatePreferred { .. } => "Temporal Supersession".to_string(),
            ResolutionVerdict::ScopePartitioned => "Scope Partitioned".to_string(),
            ResolutionVerdict::UnresolvedDispute => "Unresolved Dispute".to_string(),
        };

        out.push(DisputedClaimSummary {
            conflict_id: cell.conflict_id.clone(),
            subject: cell.subject_key.clone(),
            position_a: format!("{} {}", safe_truncate_utf8(&cell.statement_a, 75), cit_a).trim().to_string(),
            position_b: format!("{} {}", safe_truncate_utf8(&cell.statement_b, 75), cit_b).trim().to_string(),
            verdict_label,
            rationale: cell.adjudication_rationale.clone(),
        });
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::{
        TextSpan,
        research::{
            claim_extractor::ClaimExtractor,
            contradiction_matrix::ContradictionConfig,
            credibility::SourceCredibilityScorer,
            question_tree::DecomposerConfig,
        },
    };

    #[test]
    fn synthesizes_strictly_grounded_report_with_zero_hallucinations() {
        let mut tree = QuestionTree::decompose(
            "Evaluate DuckDB vectorized query throughput",
            DecomposerConfig::default(),
        )
        .expect("tree");
        let node_id = tree.open_frontier_nodes()[0].id.clone();

        let doc = SourceDocument::new(
            "https://duckdb.org/docs/vectorized-engine",
            "DuckDB Vectorized Execution Architecture",
            "DuckDB vectorized execution processes 2048 tuples per vector batch with 94.2% CPU cache hit rate.",
        );
        let scorer = SourceCredibilityScorer::default();
        let (cred_map, diversity) = scorer.evaluate_corpus(std::slice::from_ref(&doc));

        let passage = EvidencePassage {
            passage_id: "pas-duck-1".into(),
            doc_id: doc.doc_id.clone(),
            root_domain: doc.root_domain(),
            span: TextSpan::new(0, doc.raw_text.len()),
            quote: doc.raw_text.clone(),
            relevance_score: 2.8,
            source_credibility: cred_map[&doc.doc_id].composite_score,
        };

        let extractor = ClaimExtractor::default();
        let claims = extractor.extract_from_passages(
            &node_id,
            std::slice::from_ref(&passage),
            &cred_map,
            &["DuckDB".into()],
        );
        let clusters = extractor.cluster_and_corroborate(&claims);
        tree.record_node_evidence(&node_id, &["c1".into()], &["duckdb.org".into()], 0.80, 0)
            .expect("record");

        let mut docs_map = BTreeMap::new();
        docs_map.insert(doc.doc_id.clone(), doc);
        let mut pas_map = BTreeMap::new();
        pas_map.insert(passage.passage_id.clone(), passage);

        let contradictions =
            ContradictionMatrix::build(ContradictionConfig::default(), &clusters, &BTreeMap::new());
        let mut ledger = BudgetLedger::default();
        ledger.record_iteration(2, 1, 400, 0.80, 0.5);

        let synth = ExecutiveReportSynthesizer::default();
        let report = synth
            .synthesize(
                &tree,
                &docs_map,
                &cred_map,
                &pas_map,
                &clusters,
                &contradictions,
                &diversity,
                &ledger,
            )
            .expect("strict synthesis");

        assert!(report.grounding_audit.is_fully_verified());
        assert_eq!(report.bibliography.len(), 1);
        assert!(report.markdown.contains("[1]"));
        assert!(!report.quantitative_table.is_empty());
    }
}
