//! Inline `[n]` Citation Grounder & Evidence Span Hallucination Verifier.
//!
//! Builds canonical 1-based bibliographies (`[1]`, `[2]`, ...) backed by exact
//! `TextSpan` slices in retrieved `SourceDocument`s, attaches inline `[n]`
//! markers to synthesized claims, and runs a strict multi-check entailment audit
//! verifying:
//! 1. Every factual assertion carries at least one valid `[n]` citation marker.
//! 2. Every `[n]` marker resolves to an existing `BibliographyEntry` whose
//!    `EvidencePassage` byte-span exactly matches the original `SourceDocument`.
//! 3. Lexical content terms, numeric quantities, and polarity in the synthesized
//!    sentence are grounded in the cited evidence spans (no fabricated numbers or
//!    inverted negations!).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsError, KnowledgeOpsResult, TextSpan, tokenize_content_terms,
    research::{
        claim_extractor::{
            ClaimPolarity, CorroboratedClaimCluster, detect_polarity, extract_numeric_quantities,
        },
        credibility::{DomainTier, EvidencePassage, SourceDocument},
        query_planner::split_sentence_byte_spans,
    },
};

/// Single 1-based `[index]` bibliography entry mapping back to verified evidence spans.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BibliographyEntry {
    /// 1-based citation index (`1` renders as `[1]`).
    pub index: usize,
    pub doc_id: String,
    pub url: String,
    pub title: String,
    pub root_domain: String,
    pub tier: DomainTier,
    pub credibility_score: f64,
    pub verified_spans: Vec<VerifiedQuoteSpan>,
}

/// Exact UTF-8 quote span verified against `SourceDocument::raw_text`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifiedQuoteSpan {
    pub passage_id: String,
    pub span: TextSpan,
    pub exact_quote: String,
}

/// Canonical bibliography registry assigning deterministic `[1]..=[N]` indices.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CitationBibliography {
    entries: Vec<BibliographyEntry>,
    doc_to_index: BTreeMap<String, usize>,
    passage_to_index: BTreeMap<String, usize>,
}

impl CitationBibliography {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn entries(&self) -> &[BibliographyEntry] {
        &self.entries
    }

    pub fn get_by_index(&self, one_based_index: usize) -> Option<&BibliographyEntry> {
        if one_based_index == 0 {
            return None;
        }
        self.entries.get(one_based_index - 1)
    }

    pub fn index_for_passage(&self, passage_id: &str) -> Option<usize> {
        self.passage_to_index.get(passage_id).copied()
    }

    pub fn index_for_doc(&self, doc_id: &str) -> Option<usize> {
        self.doc_to_index.get(doc_id).copied()
    }

    /// Registers a verified `EvidencePassage` into the bibliography, failing if its byte span
    /// does not match `doc.raw_text`.
    pub fn register_verified_passage(
        &mut self,
        passage: &EvidencePassage,
        doc: &SourceDocument,
        tier: DomainTier,
    ) -> KnowledgeOpsResult<usize> {
        if !passage.verify_against_document(doc) {
            return Err(KnowledgeOpsError::GroundingFailed { violations: 1 });
        }

        let quote_span = VerifiedQuoteSpan {
            passage_id: passage.passage_id.clone(),
            span: passage.span,
            exact_quote: passage.quote.clone(),
        };

        if let Some(&existing_idx) = self.doc_to_index.get(&doc.doc_id) {
            let entry = &mut self.entries[existing_idx - 1];
            if !entry
                .verified_spans
                .iter()
                .any(|s| s.passage_id == passage.passage_id)
            {
                entry.verified_spans.push(quote_span);
            }
            self.passage_to_index
                .insert(passage.passage_id.clone(), existing_idx);
            return Ok(existing_idx);
        }

        let next_idx = self.entries.len() + 1;
        let entry = BibliographyEntry {
            index: next_idx,
            doc_id: doc.doc_id.clone(),
            url: doc.url.clone(),
            title: doc.title.clone(),
            root_domain: doc.root_domain(),
            tier,
            credibility_score: passage.source_credibility,
            verified_spans: vec![quote_span],
        };
        self.entries.push(entry);
        self.doc_to_index.insert(doc.doc_id.clone(), next_idx);
        self.passage_to_index
            .insert(passage.passage_id.clone(), next_idx);
        Ok(next_idx)
    }

    /// Formats inline citation markers (`[1][3]`) for all passages backing a `CorroboratedClaimCluster`.
    pub fn format_cluster_citations(&self, cluster: &CorroboratedClaimCluster) -> String {
        let mut indices: BTreeSet<usize> = BTreeSet::new();
        for pid in &cluster.supporting_passage_ids {
            if let Some(idx) = self.index_for_passage(pid) {
                indices.insert(idx);
            }
        }
        for did in &cluster.supporting_doc_ids {
            if let Some(idx) = self.index_for_doc(did) {
                indices.insert(idx);
            }
        }
        indices
            .into_iter()
            .map(|i| format!("[{i}]"))
            .collect::<Vec<_>>()
            .join("")
    }
}

/// Specific grounding defect detected during sentence-level verification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum GroundingViolation {
    /// Factual sentence contains zero `[n]` inline citations.
    MissingInlineCitation,
    /// Sentence cites `[n]` where `n` does not exist in `CitationBibliography`.
    DanglingCitationIndex { cited_index: usize },
    /// Bibliography span failed byte-exact slice verification against `SourceDocument`.
    CorruptedDocumentSpan { cited_index: usize, doc_id: String },
    /// Content token overlap between synthesized sentence and cited spans fell below minimum threshold.
    InsufficientLexicalEntailment {
        overlap_ratio: f64,
        required_ratio: f64,
    },
    /// Synthesized sentence asserts a number not supported by any of its cited `[n]` spans.
    UngroundedNumericQuantity {
        asserted_value: f64,
        unit: String,
    },
    /// Synthesized sentence inverted affirmative/negative polarity relative to all cited spans.
    PolarityInversionFromEvidence {
        sentence_polarity: ClaimPolarity,
    },
}

/// Audit result for one factual sentence in a synthesized report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SentenceGroundingAudit {
    pub sentence: String,
    pub cited_indices: Vec<usize>,
    pub lexical_support_ratio: f64,
    pub violations: Vec<GroundingViolation>,
}

impl SentenceGroundingAudit {
    pub fn is_grounded(&self) -> bool {
        self.violations.is_empty()
    }
}

/// Complete verification report across all prose sections of an executive report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundingVerificationReport {
    pub total_factual_sentences: usize,
    pub grounded_sentences: usize,
    pub ungrounded_sentences: usize,
    pub citation_precision: f64,
    pub sentence_grounding_rate: f64,
    pub audits: Vec<SentenceGroundingAudit>,
}

impl GroundingVerificationReport {
    pub fn is_fully_verified(&self) -> bool {
        self.ungrounded_sentences == 0
    }
}

/// Configuration thresholds for the inline `[n]` citation verifier.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GroundingVerifierConfig {
    /// Minimum fraction of sentence content tokens that must appear in the union of cited `[n]` spans.
    pub min_lexical_support_ratio: f64,
    /// Relative rounding tolerance when matching synthesized numbers against cited evidence spans (`0.03` = 3%).
    pub numeric_match_tolerance: f64,
    /// Whether polarity flips against unanimous cited spans fail verification.
    pub enforce_polarity_consistency: bool,
}

impl Default for GroundingVerifierConfig {
    fn default() -> Self {
        Self {
            min_lexical_support_ratio: 0.35,
            numeric_match_tolerance: 0.03,
            enforce_polarity_consistency: true,
        }
    }
}

/// Inline `[n]` citation grounder and hallucination auditor.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CitationGrounder {
    pub config: GroundingVerifierConfig,
}

impl CitationGrounder {
    pub fn new(config: GroundingVerifierConfig) -> Self {
        Self { config }
    }

    /// Synthesizes a grounded claim line appending sorted `[n]` markers and rejecting claims lacking verified spans.
    pub fn ground_cluster_statement(
        &self,
        cluster: &CorroboratedClaimCluster,
        bibliography: &CitationBibliography,
    ) -> Option<String> {
        let markers = bibliography.format_cluster_citations(cluster);
        if markers.is_empty() {
            return None;
        }
        let trimmed = cluster.canonical_statement.trim();
        let (body, terminal) = match trimmed.chars().next_back() {
            Some(ch) if matches!(ch, '.' | '!' | '?') => {
                (&trimmed[..trimmed.len() - ch.len_utf8()], ch)
            }
            _ => (trimmed, '.'),
        };
        Some(format!("{body} {markers}{terminal}"))
    }

    /// Audits every factual prose line/sentence in `markdown`, verifying all `[n]` citations
    /// against `bibliography` and the raw `documents` map.
    pub fn verify_markdown_report(
        &self,
        markdown: &str,
        bibliography: &CitationBibliography,
        documents: &BTreeMap<String, SourceDocument>,
    ) -> GroundingVerificationReport {
        let mut audits = Vec::new();
        let mut in_bibliography_section = false;
        let mut in_code_fence = false;

        for raw_line in markdown.lines() {
            let line = raw_line.trim();
            if line.starts_with("```") {
                in_code_fence = !in_code_fence;
                continue;
            }
            if in_code_fence || line.is_empty() {
                continue;
            }
            if line.starts_with('#') {
                let heading_lower = line.to_lowercase();
                in_bibliography_section = heading_lower.contains("bibliography")
                    || heading_lower.contains("references")
                    || heading_lower.contains("sources")
                    || heading_lower.contains("methodology")
                    || heading_lower.contains("open questions")
                    || heading_lower.contains("knowledge gaps");
                continue;
            }
            if in_bibliography_section || is_structural_markdown_line(line) {
                continue;
            }

            let clean_line = strip_markdown_bullet_prefix(line);
            for span in split_sentence_byte_spans(clean_line) {
                let Some(sentence) = span.slice(clean_line) else {
                    continue;
                };
                if is_meta_transition_sentence(sentence) {
                    continue;
                }
                audits.push(self.audit_sentence(sentence, bibliography, documents));
            }
        }

        let total = audits.len();
        let grounded = audits.iter().filter(|a| a.is_grounded()).count();
        let ungrounded = total.saturating_sub(grounded);

        let mut total_citations = 0usize;
        let mut valid_citations = 0usize;
        for a in &audits {
            for &idx in &a.cited_indices {
                total_citations += 1;
                if bibliography.get_by_index(idx).is_some()
                    && !a.violations.iter().any(|v| {
                        matches!(
                            v,
                            GroundingViolation::DanglingCitationIndex { cited_index }
                            | GroundingViolation::CorruptedDocumentSpan { cited_index, .. }
                            if *cited_index == idx
                        )
                    })
                {
                    valid_citations += 1;
                }
            }
        }

        let citation_precision = if total_citations == 0 {
            1.0
        } else {
            (valid_citations as f64) / (total_citations as f64)
        };
        let sentence_grounding_rate = if total == 0 {
            1.0
        } else {
            (grounded as f64) / (total as f64)
        };

        GroundingVerificationReport {
            total_factual_sentences: total,
            grounded_sentences: grounded,
            ungrounded_sentences: ungrounded,
            citation_precision,
            sentence_grounding_rate,
            audits,
        }
    }

    /// Filters out or tags any ungrounded sentences so downstream output is 100% span-verified.
    pub fn prune_ungrounded_lines(
        &self,
        markdown: &str,
        bibliography: &CitationBibliography,
        documents: &BTreeMap<String, SourceDocument>,
    ) -> String {
        let mut out_lines = Vec::new();
        let mut in_exempt_section = false;

        for raw_line in markdown.lines() {
            let trimmed = raw_line.trim();
            if trimmed.starts_with('#') {
                let lower = trimmed.to_lowercase();
                in_exempt_section = lower.contains("bibliography")
                    || lower.contains("references")
                    || lower.contains("methodology")
                    || lower.contains("open questions")
                    || lower.contains("knowledge gaps");
                out_lines.push(raw_line.to_string());
                continue;
            }
            if in_exempt_section || trimmed.is_empty() || is_structural_markdown_line(trimmed) {
                out_lines.push(raw_line.to_string());
                continue;
            }

            let clean = strip_markdown_bullet_prefix(trimmed);
            let spans = split_sentence_byte_spans(clean);
            let all_ok = spans.into_iter().all(|sp| {
                sp.slice(clean).is_none_or(|sent| {
                    is_meta_transition_sentence(sent)
                        || self
                            .audit_sentence(sent, bibliography, documents)
                            .is_grounded()
                })
            });
            if all_ok {
                out_lines.push(raw_line.to_string());
            }
        }

        out_lines.join("\n")
    }

    pub fn audit_sentence(
        &self,
        sentence: &str,
        bibliography: &CitationBibliography,
        documents: &BTreeMap<String, SourceDocument>,
    ) -> SentenceGroundingAudit {
        let (prose_without_markers, cited_indices) = extract_inline_citation_indices(sentence);
        let mut violations = Vec::new();

        if cited_indices.is_empty() {
            violations.push(GroundingViolation::MissingInlineCitation);
            return SentenceGroundingAudit {
                sentence: sentence.to_string(),
                cited_indices,
                lexical_support_ratio: 0.0,
                violations,
            };
        }

        let mut combined_evidence_text = String::new();
        let mut evidence_polarities = Vec::new();

        for &idx in &cited_indices {
            let Some(entry) = bibliography.get_by_index(idx) else {
                violations.push(GroundingViolation::DanglingCitationIndex { cited_index: idx });
                continue;
            };
            let Some(doc) = documents.get(&entry.doc_id) else {
                violations.push(GroundingViolation::CorruptedDocumentSpan {
                    cited_index: idx,
                    doc_id: entry.doc_id.clone(),
                });
                continue;
            };

            for vs in &entry.verified_spans {
                match vs.span.slice(&doc.raw_text) {
                    Some(slice) if slice == vs.exact_quote => {
                        if !combined_evidence_text.is_empty() {
                            combined_evidence_text.push(' ');
                        }
                        combined_evidence_text.push_str(slice);
                        evidence_polarities.push(detect_polarity(slice));
                    }
                    _ => {
                        violations.push(GroundingViolation::CorruptedDocumentSpan {
                            cited_index: idx,
                            doc_id: entry.doc_id.clone(),
                        });
                    }
                }
            }
        }

        if combined_evidence_text.is_empty() {
            return SentenceGroundingAudit {
                sentence: sentence.to_string(),
                cited_indices,
                lexical_support_ratio: 0.0,
                violations,
            };
        }

        // 1. Lexical entailment check (excluding scaffolding metadata badges like "(Confidence: 84%)")
        let core_prose = strip_confidence_badge(&prose_without_markers);
        let sentence_tokens: BTreeSet<String> = tokenize_content_terms(&core_prose)
            .into_iter()
            .filter(|t| !t.chars().all(|c| c.is_ascii_digit()))
            .collect();
        let evidence_tokens: BTreeSet<String> = tokenize_content_terms(&combined_evidence_text)
            .into_iter()
            .collect();

        let lexical_support_ratio = if sentence_tokens.is_empty() {
            1.0
        } else {
            let matched = sentence_tokens
                .iter()
                .filter(|t| evidence_tokens.contains(*t))
                .count() as f64;
            matched / (sentence_tokens.len() as f64)
        };

        if lexical_support_ratio < self.config.min_lexical_support_ratio {
            violations.push(GroundingViolation::InsufficientLexicalEntailment {
                overlap_ratio: lexical_support_ratio,
                required_ratio: self.config.min_lexical_support_ratio,
            });
        }

        // 2. Numeric quantity grounding check
        let asserted_nums = extract_numeric_quantities(&core_prose);
        let evidence_nums = extract_numeric_quantities(&combined_evidence_text);
        for aq in &asserted_nums {
            let matched = evidence_nums.iter().any(|eq| {
                if aq.family == eq.family {
                    let denom = aq.canonical_value.abs().max(eq.canonical_value.abs()).max(1e-9);
                    ((aq.canonical_value - eq.canonical_value).abs() / denom)
                        <= self.config.numeric_match_tolerance
                } else {
                    let denom = aq.raw_value.abs().max(eq.raw_value.abs()).max(1e-9);
                    ((aq.raw_value - eq.raw_value).abs() / denom)
                        <= self.config.numeric_match_tolerance
                }
            });
            if !matched {
                violations.push(GroundingViolation::UngroundedNumericQuantity {
                    asserted_value: aq.raw_value,
                    unit: aq.raw_unit.clone(),
                });
            }
        }

        // 3. Polarity inversion check
        if self.config.enforce_polarity_consistency && !evidence_polarities.is_empty() {
            let sent_pol = detect_polarity(&core_prose);
            let all_affirmative = evidence_polarities
                .iter()
                .all(|&p| p == ClaimPolarity::Affirmative);
            let all_negative = evidence_polarities
                .iter()
                .all(|&p| p == ClaimPolarity::Negative);
            if (sent_pol == ClaimPolarity::Negative && all_affirmative)
                || (sent_pol == ClaimPolarity::Affirmative && all_negative)
            {
                violations.push(GroundingViolation::PolarityInversionFromEvidence {
                    sentence_polarity: sent_pol,
                });
            }
        }

        SentenceGroundingAudit {
            sentence: sentence.to_string(),
            cited_indices,
            lexical_support_ratio,
            violations,
        }
    }
}

/// Parses `[1]`, `[2, 4]`, or `[1][3]` inline citation tags from a sentence, returning
/// `(prose_with_tags_removed, deduplicated_sorted_indices)`.
pub fn extract_inline_citation_indices(sentence: &str) -> (String, Vec<usize>) {
    let mut indices = BTreeSet::new();
    let mut clean = String::with_capacity(sentence.len());
    let chars: Vec<char> = sentence.chars().collect();
    let mut i = 0usize;

    while i < chars.len() {
        if chars[i] == '[' {
            let mut j = i + 1;
            while j < chars.len() && chars[j] != ']' && chars[j] != '[' {
                j += 1;
            }
            if j < chars.len() && chars[j] == ']' {
                let inside: String = chars[i + 1..j].iter().collect();
                let parsed_nums: Result<Vec<usize>, _> = inside
                    .split([',', ';'])
                    .map(|part| part.trim().parse::<usize>())
                    .collect();
                if let Ok(nums) = parsed_nums
                    && !nums.is_empty()
                    && nums.iter().all(|&n| n > 0)
                {
                    for n in nums {
                        indices.insert(n);
                    }
                    i = j + 1;
                    continue;
                }
            }
        }
        clean.push(chars[i]);
        i += 1;
    }

    (
        clean.split_whitespace().collect::<Vec<_>>().join(" "),
        indices.into_iter().collect(),
    )
}

fn is_structural_markdown_line(line: &str) -> bool {
    line.starts_with('|')
        || line.starts_with("---")
        || line.starts_with("> [!")
}

fn strip_markdown_bullet_prefix(line: &str) -> &str {
    let trimmed = line
        .strip_prefix("- ")
        .or_else(|| line.strip_prefix("* "))
        .unwrap_or(line);
    // Strip leading numbered list `1. ` if present
    if let Some(dot_pos) = trimmed.find(". ")
        && dot_pos <= 3
        && trimmed[..dot_pos].chars().all(|c| c.is_ascii_digit())
    {
        return trimmed[dot_pos + 2..].trim_start();
    }
    trimmed
}

fn strip_confidence_badge(text: &str) -> String {
    // Strips trailing metadata badges such as `— Confidence: 86%` or `[Confidence: 86%]`
    if let Some(idx) = text.find("— Confidence:") {
        return text[..idx].trim().to_string();
    }
    if let Some(idx) = text.find("(Confidence:") {
        return text[..idx].trim().to_string();
    }
    text.to_string()
}

fn is_meta_transition_sentence(sentence: &str) -> bool {
    let lower = sentence.trim().to_lowercase();
    lower.starts_with("research objective:")
        || lower.starts_with("convergence status:")
        || lower.starts_with("no unresolved contradictions")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn verifies_exact_span_grounding_and_catches_hallucinated_numbers_and_polarity_flips() {
        let doc = SourceDocument::new(
            "https://postgresql.org/docs/mvcc",
            "PostgreSQL MVCC Benchmark",
            "PostgreSQL 17 vacuum reduced B-tree index bloat by 42.5% under write-heavy workloads.",
        );
        let passage = EvidencePassage {
            passage_id: "p-pg17".into(),
            doc_id: doc.doc_id.clone(),
            root_domain: doc.root_domain(),
            span: TextSpan::new(0, doc.raw_text.len()),
            quote: doc.raw_text.clone(),
            relevance_score: 3.1,
            source_credibility: 0.90,
        };

        let mut bib = CitationBibliography::new();
        let idx = bib
            .register_verified_passage(&passage, &doc, DomainTier::OfficialDocumentation)
            .expect("register");
        assert_eq!(idx, 1);

        let mut docs = BTreeMap::new();
        docs.insert(doc.doc_id.clone(), doc);

        let grounder = CitationGrounder::default();

        // 1. Valid grounded report sentence
        let valid_md = "## Key Findings\n- PostgreSQL 17 vacuum reduced B-tree index bloat by 42.5% under write-heavy workloads [1].";
        let rep_ok = grounder.verify_markdown_report(valid_md, &bib, &docs);
        assert!(rep_ok.is_fully_verified());
        assert_eq!(rep_ok.grounded_sentences, 1);

        // 2. Fabricated number (88.0% instead of 42.5%) -> caught!
        let bad_num_md = "## Key Findings\n- PostgreSQL 17 vacuum reduced B-tree index bloat by 88.0% under write-heavy workloads [1].";
        let rep_bad_num = grounder.verify_markdown_report(bad_num_md, &bib, &docs);
        assert!(!rep_bad_num.is_fully_verified());
        assert!(rep_bad_num.audits[0].violations.iter().any(|v| matches!(
            v,
            GroundingViolation::UngroundedNumericQuantity { .. }
        )));

        // 3. Polarity flip ("never reduced" vs affirmative) -> caught!
        let bad_pol_md = "## Key Findings\n- PostgreSQL 17 vacuum never reduced B-tree index bloat by 42.5% [1].";
        let rep_bad_pol = grounder.verify_markdown_report(bad_pol_md, &bib, &docs);
        assert!(!rep_bad_pol.is_fully_verified());
        assert!(rep_bad_pol.audits[0].violations.iter().any(|v| matches!(
            v,
            GroundingViolation::PolarityInversionFromEvidence { .. }
        )));
    }
}
