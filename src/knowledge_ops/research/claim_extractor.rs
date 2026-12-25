//! Cross-Source Atomic Claim Extraction, Unit Normalization & Bayesian Corroboration.
//!
//! Extracts structured atomic propositions from verified `EvidencePassage` spans,
//! parses quantitative measurements with unit-family normalization, detects polarity
//! and causal/conditional modality, and clusters equivalent claims across independent
//! non-syndicated sources using log-odds Bayesian credibility pooling.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    TextSpan, deterministic_digest_hex, tokenize_content_terms,
    research::{
        credibility::{CredibilityProfile, EvidencePassage},
        question_tree::QuestionNodeId,
        query_planner::split_sentence_byte_spans,
    },
};

pub type ClaimId = String;
pub type ClaimClusterId = String;

/// Epistemic polarity of an extracted atomic statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ClaimPolarity {
    Affirmative,
    Negative,
    Conditional,
    Uncertain,
}

/// Proposition category determining verification and comparison rules.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ClaimModality {
    EmpiricalFact,
    NumericMeasurement,
    CausalAssertion,
    ComparativeRanking,
    ForecastOrProjection,
}

/// Canonical physical / domain unit family so `1,500 ms` and `1.5 s` normalize cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum UnitFamily {
    DurationMillis,
    ThroughputPerSec,
    Percentage,
    BytesSize,
    CurrencyUsd,
    MultiplierFactor,
    DimensionlessCount,
}

/// Normalized quantitative measurement extracted from a claim sentence.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NumericQuantity {
    pub raw_value: f64,
    pub raw_unit: String,
    pub canonical_value: f64,
    pub family: UnitFamily,
    /// Metric attribute terms immediately neighboring the quantity (e.g. `["p99", "latency"]`).
    pub metric_context: Vec<String>,
}

/// Single atomic claim anchored to an exact sub-span of an `EvidencePassage`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtomicClaim {
    pub claim_id: ClaimId,
    pub question_node_id: QuestionNodeId,
    pub passage_id: String,
    pub doc_id: String,
    pub root_domain: String,
    pub syndication_cluster_id: String,
    /// Exact byte span inside the parent `SourceDocument::raw_text`.
    pub document_span: TextSpan,
    pub statement: String,
    pub subject_key: String,
    pub predicate_terms: Vec<String>,
    pub polarity: ClaimPolarity,
    pub modality: ClaimModality,
    pub quantities: Vec<NumericQuantity>,
    pub year_anchor: Option<u16>,
    pub scope_qualifiers: Vec<String>,
    pub source_credibility: f64,
}

/// Multi-source corroborated claim group pooling independent non-echo evidence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CorroboratedClaimCluster {
    pub cluster_id: ClaimClusterId,
    pub question_node_id: QuestionNodeId,
    pub canonical_statement: String,
    pub subject_key: String,
    pub predicate_signature: Vec<String>,
    pub dominant_polarity: ClaimPolarity,
    pub modality: ClaimModality,
    pub member_claim_ids: Vec<ClaimId>,
    pub supporting_passage_ids: Vec<String>,
    pub supporting_doc_ids: Vec<String>,
    pub independent_domains: BTreeSet<String>,
    pub independent_syndication_clusters: BTreeSet<String>,
    pub representative_quantities: Vec<NumericQuantity>,
    pub latest_year_anchor: Option<u16>,
    /// Posterior probability in `(0.0, 1.0)` computed via independent log-odds Bayesian pooling.
    pub posterior_confidence: f64,
}

/// Configuration for claim extraction and cross-source clustering.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ClaimExtractorConfig {
    /// Minimum content-token count for a sentence to qualify as an atomic factual claim.
    pub min_claim_content_tokens: usize,
    /// Token overlap threshold for merging compatible claims into the same corroboration cluster.
    pub cluster_predicate_similarity_threshold: f64,
    /// Maximum relative numeric difference (`|a - b| / max(|a|, |b|)`) allowed inside one consensus cluster.
    pub numeric_consensus_tolerance: f64,
    /// Prior belief before observing retrieved sources.
    pub bayesian_prior: f64,
}

impl Default for ClaimExtractorConfig {
    fn default() -> Self {
        Self {
            min_claim_content_tokens: 4,
            cluster_predicate_similarity_threshold: 0.48,
            numeric_consensus_tolerance: 0.12,
            bayesian_prior: 0.42,
        }
    }
}

/// Stateful claim extractor and cross-source Bayesian aggregator.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClaimExtractor {
    pub config: ClaimExtractorConfig,
}

impl ClaimExtractor {
    pub fn new(config: ClaimExtractorConfig) -> Self {
        Self { config }
    }

    /// Extracts atomic claims from `passages`, preserving exact byte offsets into the underlying `SourceDocument`.
    pub fn extract_from_passages(
        &self,
        question_node_id: &str,
        passages: &[EvidencePassage],
        credibility_map: &BTreeMap<String, CredibilityProfile>,
        known_entities: &[String],
    ) -> Vec<AtomicClaim> {
        let mut claims = Vec::new();
        let mut seen_doc_spans: BTreeSet<(String, TextSpan)> = BTreeSet::new();

        for passage in passages {
            let sentence_rel_spans = split_sentence_byte_spans(&passage.quote);
            let profile = credibility_map.get(&passage.doc_id);
            let cred = profile
                .map(|p| p.composite_score)
                .unwrap_or(passage.source_credibility);
            let syn_cluster = profile
                .map(|p| p.syndication_cluster_id.clone())
                .unwrap_or_else(|| passage.doc_id.clone());

            for rel in sentence_rel_spans {
                let Some(sentence) = rel.slice(&passage.quote) else {
                    continue;
                };
                if is_interrogative_or_boilerplate(sentence) {
                    continue;
                }
                let content_tokens = tokenize_content_terms(sentence);
                if content_tokens.len() < self.config.min_claim_content_tokens {
                    continue;
                }

                let doc_span = TextSpan::new(
                    passage.span.start_byte + rel.start_byte,
                    passage.span.start_byte + rel.end_byte,
                );
                if !seen_doc_spans.insert((passage.doc_id.clone(), doc_span)) {
                    continue;
                }

                let polarity = detect_polarity(sentence);
                let quantities = extract_numeric_quantities(sentence);
                let modality = classify_modality(sentence, &quantities);
                let subject_key = identify_subject_key(sentence, &content_tokens, known_entities);
                let predicate_terms: Vec<String> = content_tokens
                    .into_iter()
                    .filter(|t| !t.eq_ignore_ascii_case(&subject_key) && !t.chars().all(|c| c.is_ascii_digit()))
                    .take(12)
                    .collect();
                let year_anchor = extract_year_anchor(sentence);
                let scope_qualifiers = extract_scope_qualifiers(sentence);

                let claim_id = format!(
                    "clm-{}",
                    deterministic_digest_hex(
                        &format!("{}:{}:{}", passage.doc_id, doc_span.start_byte, doc_span.end_byte),
                        10,
                    )
                );

                claims.push(AtomicClaim {
                    claim_id,
                    question_node_id: question_node_id.to_string(),
                    passage_id: passage.passage_id.clone(),
                    doc_id: passage.doc_id.clone(),
                    root_domain: passage.root_domain.clone(),
                    syndication_cluster_id: syn_cluster.clone(),
                    document_span: doc_span,
                    statement: sentence.to_string(),
                    subject_key,
                    predicate_terms,
                    polarity,
                    modality,
                    quantities,
                    year_anchor,
                    scope_qualifiers,
                    source_credibility: cred,
                });
            }
        }

        claims
    }

    /// Clusters semantically agreeing claims and computes Bayesian corroborated confidence
    /// strictly across independent syndication clusters (preventing echo-chamber inflation).
    pub fn cluster_and_corroborate(&self, claims: &[AtomicClaim]) -> Vec<CorroboratedClaimCluster> {
        let mut clusters: Vec<Vec<&AtomicClaim>> = Vec::new();

        for claim in claims {
            let mut matched_idx = None;
            for (idx, group) in clusters.iter().enumerate() {
                let anchor = group[0];
                if self.are_claims_corroborating(anchor, claim) {
                    matched_idx = Some(idx);
                    break;
                }
            }
            match matched_idx {
                Some(idx) => clusters[idx].push(claim),
                None => clusters.push(vec![claim]),
            }
        }

        let mut results = Vec::new();
        for mut group in clusters {
            // Sort members so the highest-credibility claim serves as canonical representative
            group.sort_by(|a, b| {
                b.source_credibility
                    .partial_cmp(&a.source_credibility)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
            let canonical = group[0];

            // Deduplicate by syndication_cluster_id AND root_domain for independent Bayesian pooling
            let mut best_cred_by_syn: BTreeMap<String, f64> = BTreeMap::new();
            let mut independent_domains = BTreeSet::new();
            let mut independent_syns = BTreeSet::new();
            let mut member_ids = Vec::new();
            let mut passage_ids = Vec::new();
            let mut doc_ids = Vec::new();
            let mut latest_year: Option<u16> = None;

            for member in &group {
                member_ids.push(member.claim_id.clone());
                if !passage_ids.contains(&member.passage_id) {
                    passage_ids.push(member.passage_id.clone());
                }
                if !doc_ids.contains(&member.doc_id) {
                    doc_ids.push(member.doc_id.clone());
                }
                independent_domains.insert(member.root_domain.clone());
                independent_syns.insert(member.syndication_cluster_id.clone());
                if let Some(yr) = member.year_anchor {
                    latest_year = Some(latest_year.map_or(yr, |cur| cur.max(yr)));
                }

                // Independent evidence key combines syndication cluster and root domain
                let indep_key = format!("{}@{}", member.syndication_cluster_id, member.root_domain);
                // Furthermore ensure one syndication cluster across 5 domains only counts once!
                let entry = best_cred_by_syn
                    .entry(member.syndication_cluster_id.clone())
                    .or_insert(0.0_f64);
                let _ = indep_key;
                *entry = entry.max(member.source_credibility);
            }

            // Also cap per-domain contribution if multiple distinct pages came from the exact same root_domain
            let mut domain_seen_count: BTreeMap<String, usize> = BTreeMap::new();
            let mut independent_likelihoods = Vec::new();
            for member in &group {
                if let Some(&best_syn) = best_cred_by_syn.get(&member.syndication_cluster_id)
                    && (member.source_credibility - best_syn).abs() < 1e-9
                {
                    best_cred_by_syn.remove(&member.syndication_cluster_id);
                    let dom_rank = domain_seen_count
                        .entry(member.root_domain.clone())
                        .or_insert(0);
                    *dom_rank += 1;
                    // Second claim from the same domain gets dampened marginal weight
                    let effective_cred = if *dom_rank == 1 {
                        member.source_credibility
                    } else {
                        0.50 + (member.source_credibility - 0.50) * 0.35
                    };
                    independent_likelihoods.push(effective_cred);
                }
            }

            let posterior = compute_bayesian_corroboration(
                self.config.bayesian_prior,
                &independent_likelihoods,
                canonical.polarity,
            );

            let cluster_id = format!(
                "ccl-{}",
                deterministic_digest_hex(
                    &format!("{}:{}", canonical.question_node_id, canonical.claim_id),
                    10,
                )
            );

            results.push(CorroboratedClaimCluster {
                cluster_id,
                question_node_id: canonical.question_node_id.clone(),
                canonical_statement: canonical.statement.clone(),
                subject_key: canonical.subject_key.clone(),
                predicate_signature: canonical.predicate_terms.clone(),
                dominant_polarity: canonical.polarity,
                modality: canonical.modality,
                member_claim_ids: member_ids,
                supporting_passage_ids: passage_ids,
                supporting_doc_ids: doc_ids,
                independent_domains,
                independent_syndication_clusters: independent_syns,
                representative_quantities: canonical.quantities.clone(),
                latest_year_anchor: latest_year,
                posterior_confidence: posterior,
            });
        }

        results.sort_by(|a, b| {
            b.posterior_confidence
                .partial_cmp(&a.posterior_confidence)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results
    }

    fn are_claims_corroborating(&self, a: &AtomicClaim, b: &AtomicClaim) -> bool {
        if a.question_node_id != b.question_node_id {
            return false;
        }
        if a.subject_key != b.subject_key {
            return false;
        }
        // Polarity must be compatible (opposing polarities belong in separate clusters for ContradictionMatrix!)
        let polarity_compatible = match (a.polarity, b.polarity) {
            (ClaimPolarity::Affirmative, ClaimPolarity::Negative)
            | (ClaimPolarity::Negative, ClaimPolarity::Affirmative) => false,
            _ => true,
        };
        if !polarity_compatible {
            return false;
        }

        let pred_sim = predicate_jaccard(&a.predicate_terms, &b.predicate_terms);
        if pred_sim < self.config.cluster_predicate_similarity_threshold {
            return false;
        }

        // If both report quantities in the same unit family, check numeric tolerance
        for qa in &a.quantities {
            for qb in &b.quantities {
                if qa.family == qb.family && shares_metric_context(qa, qb) {
                    let denom = qa.canonical_value.abs().max(qb.canonical_value.abs()).max(1e-9);
                    let rel_diff = (qa.canonical_value - qb.canonical_value).abs() / denom;
                    if rel_diff > self.config.numeric_consensus_tolerance {
                        return false;
                    }
                }
            }
        }
        true
    }
}

/// Computes posterior probability via log-odds pooling across independent source reliability scores.
pub fn compute_bayesian_corroboration(
    prior: f64,
    independent_credibilities: &[f64],
    polarity: ClaimPolarity,
) -> f64 {
    let p0 = prior.clamp(0.10, 0.90);
    let mut log_odds = (p0 / (1.0 - p0)).ln();

    for &cred in independent_credibilities {
        // Map source composite score in [0.05, 0.99] into a conservative true-positive / false-positive likelihood ratio
        let reliability = (0.50 + 0.42 * cred).clamp(0.51, 0.93);
        let lr = reliability / (1.0 - reliability);
        log_odds += lr.ln() * 0.65;
    }

    if matches!(polarity, ClaimPolarity::Uncertain) {
        log_odds *= 0.72;
    }

    let odds = log_odds.exp();
    (odds / (1.0 + odds)).clamp(0.05, 0.985)
}

pub fn predicate_jaccard(lhs: &[String], rhs: &[String]) -> f64 {
    let left: BTreeSet<&str> = lhs.iter().map(String::as_str).collect();
    let right: BTreeSet<&str> = rhs.iter().map(String::as_str).collect();
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let inter = left.intersection(&right).count() as f64;
    let union = left.union(&right).count() as f64;
    inter / union
}

pub fn shares_metric_context(a: &NumericQuantity, b: &NumericQuantity) -> bool {
    if a.metric_context.is_empty() || b.metric_context.is_empty() {
        return true;
    }
    a.metric_context
        .iter()
        .any(|ma| b.metric_context.iter().any(|mb| ma == mb))
}

fn is_interrogative_or_boilerplate(sentence: &str) -> bool {
    let trimmed = sentence.trim();
    if trimmed.ends_with('?') {
        return true;
    }
    let lower = trimmed.to_lowercase();
    ["click here", "cookie policy", "all rights reserved", "subscribe to our"]
        .iter()
        .any(|bp| lower.contains(bp))
}

pub fn detect_polarity(sentence: &str) -> ClaimPolarity {
    let words: Vec<String> = sentence
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .filter(|s| !s.is_empty())
        .map(|s| s.to_lowercase())
        .collect();

    let uncertain_markers = ["may", "might", "possibly", "unclear", "unconfirmed", "rumored", "speculated"];
    if words.iter().any(|w| uncertain_markers.contains(&w.as_str())) {
        return ClaimPolarity::Uncertain;
    }

    let negation_markers = [
        "not", "no", "never", "neither", "nor", "cannot", "can't", "doesn't", "don't", "didn't",
        "won't", "isn't", "aren't", "without", "fails", "failed", "unable", "lacks", "unsupported",
    ];
    if words.iter().any(|w| negation_markers.contains(&w.as_str())) {
        return ClaimPolarity::Negative;
    }

    let conditional_markers = ["if", "unless", "provided", "assuming", "when", "only"];
    if words
        .first()
        .is_some_and(|w| conditional_markers.contains(&w.as_str()))
    {
        return ClaimPolarity::Conditional;
    }

    ClaimPolarity::Affirmative
}

fn classify_modality(sentence: &str, quantities: &[NumericQuantity]) -> ClaimModality {
    let lower = sentence.to_lowercase();
    if !quantities.is_empty() {
        return ClaimModality::NumericMeasurement;
    }
    if ["forecast", "projected", "expected by", "will reach", "by 2030"]
        .iter()
        .any(|m| lower.contains(m))
    {
        return ClaimModality::ForecastOrProjection;
    }
    if ["outperforms", "faster than", "slower than", "compared to", "higher than", "lower than"]
        .iter()
        .any(|m| lower.contains(m))
    {
        return ClaimModality::ComparativeRanking;
    }
    if ["causes", "caused by", "leads to", "results in", "due to", "because"]
        .iter()
        .any(|m| lower.contains(m))
    {
        return ClaimModality::CausalAssertion;
    }
    ClaimModality::EmpiricalFact
}

fn identify_subject_key(
    sentence: &str,
    content_tokens: &[String],
    known_entities: &[String],
) -> String {
    let lower = sentence.to_lowercase();
    for ent in known_entities {
        if lower.contains(&ent.to_lowercase()) {
            return ent.to_lowercase();
        }
    }
    // Look for first capitalized technical entity inside the sentence
    for word in sentence.split_whitespace() {
        let clean = word.trim_matches(|c: char| !c.is_alphanumeric() && c != '-' && c != '_');
        if clean.chars().skip(1).any(|c| c.is_uppercase()) {
            return clean.to_lowercase();
        }
    }
    content_tokens
        .first()
        .cloned()
        .unwrap_or_else(|| "general".to_string())
}

fn extract_year_anchor(sentence: &str) -> Option<u16> {
    let mut best: Option<u16> = None;
    for tok in sentence.split(|c: char| !c.is_ascii_digit()) {
        if tok.len() == 4
            && let Ok(yr) = tok.parse::<u16>()
            && (1990..=2039).contains(&yr)
        {
            best = Some(best.map_or(yr, |cur| cur.max(yr)));
        }
    }
    best
}

fn extract_scope_qualifiers(sentence: &str) -> Vec<String> {
    let lower = sentence.to_lowercase();
    let mut out = Vec::new();
    for marker in [
        "wan",
        "lan",
        "single-node",
        "multi-region",
        "read-heavy",
        "write-heavy",
        "p99",
        "p95",
        "median",
        "cold-start",
        "in-memory",
    ] {
        if lower.contains(marker) {
            out.push(marker.to_string());
        }
    }
    out
}

/// Parses numeric quantities and normalizes units into `UnitFamily` canonical magnitudes.
pub fn extract_numeric_quantities(sentence: &str) -> Vec<NumericQuantity> {
    let raw_tokens: Vec<&str> = sentence.split_whitespace().collect();
    let mut quantities = Vec::new();

    for (idx, &raw_tok) in raw_tokens.iter().enumerate() {
        let clean = raw_tok
            .trim_matches(|c: char| matches!(c, '(' | ')' | ',' | ';' | ':' | '"' | '\''))
            .trim_end_matches('.');
        if clean.is_empty() {
            continue;
        }

        // Skip plain 4-digit years like 2025 or version tags like v1.4
        if clean.starts_with('v') || clean.starts_with('V') {
            continue;
        }
        if clean.len() == 4
            && clean.chars().all(|c| c.is_ascii_digit())
            && let Ok(yr) = clean.parse::<u16>()
            && (1990..=2039).contains(&yr)
        {
            continue;
        }

        let is_currency = clean.starts_with('$');
        let num_body = clean.trim_start_matches('$').replace(',', "");

        // Split attached unit suffix like "14.2ms", "98.5%", "2.5x", "16GB"
        let split_pos = num_body
            .find(|c: char| !c.is_ascii_digit() && c != '.' && c != '-')
            .unwrap_or(num_body.len());
        let (digits_part, inline_unit) = num_body.split_at(split_pos);
        if digits_part.is_empty() || digits_part == "-" || digits_part == "." {
            continue;
        }
        let Ok(value) = digits_part.parse::<f64>() else {
            continue;
        };

        let next_unit = if inline_unit.is_empty() {
            raw_tokens
                .get(idx + 1)
                .map(|s| s.trim_matches(|c: char| !c.is_alphanumeric() && c != '%' && c != '/'))
                .unwrap_or("")
        } else {
            inline_unit
        };

        let unit_str = if is_currency && inline_unit.is_empty() {
            "usd"
        } else {
            next_unit
        };

        let (canonical_value, family, recognized_unit) = normalize_unit(value, unit_str, is_currency);
        if !recognized_unit && inline_unit.is_empty() && !is_currency {
            // Skip bare section numbers without units unless large count
            if value.abs() < 10.0 {
                continue;
            }
        }

        let mut metric_context = Vec::new();
        let start_ctx = idx.saturating_sub(3);
        let end_ctx = (idx + 3).min(raw_tokens.len());
        for &ctx_tok in &raw_tokens[start_ctx..end_ctx] {
            for term in tokenize_content_terms(ctx_tok) {
                if !term.chars().all(|c| c.is_ascii_digit())
                    && !term.eq_ignore_ascii_case(unit_str)
                    && !metric_context.contains(&term)
                {
                    metric_context.push(term);
                }
            }
        }

        quantities.push(NumericQuantity {
            raw_value: value,
            raw_unit: unit_str.to_lowercase(),
            canonical_value,
            family,
            metric_context,
        });
    }

    quantities
}

fn normalize_unit(value: f64, raw_unit: &str, is_currency: bool) -> (f64, UnitFamily, bool) {
    let u = raw_unit.to_lowercase();
    if is_currency || matches!(u.as_str(), "usd" | "dollars" | "dollar") {
        return (value, UnitFamily::CurrencyUsd, true);
    }
    match u.as_str() {
        "%" | "percent" | "pct" => (value, UnitFamily::Percentage, true),
        "x" | "times" => (value, UnitFamily::MultiplierFactor, true),
        "us" | "µs" | "microseconds" => (value / 1_000.0, UnitFamily::DurationMillis, true),
        "ms" | "milliseconds" | "msec" => (value, UnitFamily::DurationMillis, true),
        "s" | "sec" | "secs" | "seconds" => (value * 1_000.0, UnitFamily::DurationMillis, true),
        "rps" | "qps" | "tps" | "ops/s" | "req/s" | "requests/sec" => {
            (value, UnitFamily::ThroughputPerSec, true)
        }
        "krps" | "kqps" => (value * 1_000.0, UnitFamily::ThroughputPerSec, true),
        "kb" | "kib" => (value * 1_024.0, UnitFamily::BytesSize, true),
        "mb" | "mib" => (value * 1_048_576.0, UnitFamily::BytesSize, true),
        "gb" | "gib" => (value * 1_073_741_824.0, UnitFamily::BytesSize, true),
        "tb" | "tib" => (value * 1_099_511_627_776.0, UnitFamily::BytesSize, true),
        _ => (value, UnitFamily::DimensionlessCount, false),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::research::credibility::{SourceCredibilityScorer, SourceDocument};

    #[test]
    fn normalizes_units_and_prevents_syndication_echo_inflation() {
        let doc1 = SourceDocument::new(
            "https://usenix.org/paper/raft",
            "USENIX Raft Study",
            "Raft commit latency averaged 15.0 ms across five WAN replicas.",
        );
        let doc2 = SourceDocument::new(
            "https://acm.org/paper/raft-wan",
            "ACM WAN Study",
            "Raft commit latency averaged 0.015 s across five WAN replicas.",
        );
        // Exact syndicated duplicate of doc2 on a third blog
        let doc2_echo = SourceDocument::new(
            "https://mirrorblog.io/raft-wan",
            "ACM WAN Study Mirror",
            "Raft commit latency averaged 0.015 s across five WAN replicas.",
        );

        let scorer = SourceCredibilityScorer::default();
        let (cred_map, _) = scorer.evaluate_corpus(&[doc1.clone(), doc2.clone(), doc2_echo.clone()]);

        let passages = [doc1, doc2, doc2_echo]
            .into_iter()
            .map(|d| EvidencePassage {
                passage_id: format!("p-{}", d.doc_id),
                doc_id: d.doc_id.clone(),
                root_domain: d.root_domain(),
                span: TextSpan::new(0, d.raw_text.len()),
                quote: d.raw_text.clone(),
                relevance_score: 2.0,
                source_credibility: cred_map[&d.doc_id].composite_score,
            })
            .collect::<Vec<_>>();

        let extractor = ClaimExtractor::default();
        let claims = extractor.extract_from_passages(
            "q-1",
            &passages,
            &cred_map,
            &["Raft".to_string()],
        );
        assert_eq!(claims.len(), 3);
        // Verify 15.0 ms and 0.015 s normalized to identical 15.0 DurationMillis!
        assert!((claims[0].quantities[0].canonical_value - 15.0).abs() < 1e-6);
        assert!((claims[1].quantities[0].canonical_value - 15.0).abs() < 1e-6);

        let clusters = extractor.cluster_and_corroborate(&claims);
        assert_eq!(clusters.len(), 1);
        // 3 domains total, but only 2 independent syndication clusters!
        assert_eq!(clusters[0].independent_syndication_clusters.len(), 2);
        assert!(clusters[0].posterior_confidence > 0.72);
    }
}
