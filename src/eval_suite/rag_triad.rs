use std::collections::BTreeSet;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::eval_suite::error::EvalResult;
use crate::eval_suite::grader::{CriterionScore, EvidenceSpan, GradeResult, Grader, GradingContext};
use crate::eval_suite::transcript::RetrievedContextChunk;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ClaimVerification {
    pub claim: String,
    pub support_score: f64,
    pub best_chunk_id: Option<String>,
    pub unsupported_literals: Vec<String>,
    pub grounded: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RagTriadReport {
    pub context_precision_map: f64,
    pub context_precision_ndcg: f64,
    pub context_recall: f64,
    pub groundedness: f64,
    pub answer_relevance: f64,
    pub harmonic_triad_score: f64,
    pub claim_verifications: Vec<ClaimVerification>,
}

/// TruLens / RAGAS-style RAG Triad Evaluator measuring Context Precision, Context Recall, Groundedness, and Answer Relevance.
#[derive(Debug, Clone)]
pub struct RagTriadGrader {
    pub name: String,
    pub claim_support_threshold: f64,
    pub chunk_relevance_threshold: f64,
    pub min_triad_pass_score: f64,
}

impl Default for RagTriadGrader {
    fn default() -> Self {
        Self {
            name: "rag_triad".to_string(),
            claim_support_threshold: 0.45,
            chunk_relevance_threshold: 0.25,
            min_triad_pass_score: 0.65,
        }
    }
}

impl RagTriadGrader {
    pub fn new(min_triad_pass_score: f64) -> Self {
        Self {
            min_triad_pass_score: min_triad_pass_score.clamp(0.0, 1.0),
            ..Self::default()
        }
    }

    pub fn evaluate(&self, ctx: &GradingContext) -> RagTriadReport {
        let chunks = &ctx.retrieved_chunks;
        let output_claims = split_into_atomic_claims(&ctx.candidate_output);

        // 1. Groundedness / Faithfulness of candidate claims against retrieved chunks
        let mut verifications = Vec::with_capacity(output_claims.len());
        for claim in &output_claims {
            verifications.push(verify_claim_against_chunks(
                claim,
                chunks,
                self.claim_support_threshold,
            ));
        }
        let groundedness = if verifications.is_empty() {
            if ctx.candidate_output.trim().is_empty() {
                0.0
            } else {
                1.0
            }
        } else {
            let grounded_sum: f64 = verifications
                .iter()
                .map(|v| if v.grounded { 1.0 } else { v.support_score * 0.5 })
                .sum();
            (grounded_sum / verifications.len() as f64).clamp(0.0, 1.0)
        };

        // 2. Context Precision (MAP@K and NDCG@K) over retrieved chunks in rank order
        let target_anchor = ctx
            .reference_answer
            .as_deref()
            .unwrap_or(&ctx.candidate_output);
        let (context_precision_map, context_precision_ndcg) =
            compute_context_precision(chunks, &ctx.prompt, target_anchor, self.chunk_relevance_threshold);

        // 3. Context Recall against reference answer claims (or prompt coverage if no reference provided)
        let context_recall = match &ctx.reference_answer {
            Some(reference) => {
                let ref_claims = split_into_atomic_claims(reference);
                if ref_claims.is_empty() {
                    1.0
                } else {
                    let covered = ref_claims
                        .iter()
                        .map(|rc| {
                            let v = verify_claim_against_chunks(
                                rc,
                                chunks,
                                self.claim_support_threshold * 0.85,
                            );
                            if v.grounded { 1.0 } else { v.support_score }
                        })
                        .sum::<f64>();
                    (covered / ref_claims.len() as f64).clamp(0.0, 1.0)
                }
            }
            None => context_precision_ndcg,
        };

        // 4. Answer Relevance to prompt
        let answer_relevance = compute_answer_relevance(&ctx.prompt, &ctx.candidate_output);

        let components = [
            ((context_precision_map + context_precision_ndcg) * 0.5).max(1e-6),
            context_recall.max(1e-6),
            groundedness.max(1e-6),
            answer_relevance.max(1e-6),
        ];
        let inv_sum: f64 = components.iter().map(|v| 1.0 / *v).sum();
        let harmonic = if components.iter().any(|&v| v <= 1.5e-6) {
            0.0
        } else {
            (components.len() as f64 / inv_sum).clamp(0.0, 1.0)
        };

        RagTriadReport {
            context_precision_map,
            context_precision_ndcg,
            context_recall,
            groundedness,
            answer_relevance,
            harmonic_triad_score: harmonic,
            claim_verifications: verifications,
        }
    }
}

impl Grader for RagTriadGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let report = self.evaluate(ctx);
        let precision_combined = (report.context_precision_map + report.context_precision_ndcg) * 0.5;
        let breakdown = vec![
            CriterionScore {
                criterion_id: "context_precision".to_string(),
                score: precision_combined,
                weight: 1.0,
                passed: precision_combined >= self.min_triad_pass_score,
                explanation: format!(
                    "MAP={:.3}, NDCG={:.3}",
                    report.context_precision_map, report.context_precision_ndcg
                ),
            },
            CriterionScore {
                criterion_id: "context_recall".to_string(),
                score: report.context_recall,
                weight: 1.0,
                passed: report.context_recall >= self.min_triad_pass_score,
                explanation: format!("reference claim coverage={:.3}", report.context_recall),
            },
            CriterionScore {
                criterion_id: "groundedness".to_string(),
                score: report.groundedness,
                weight: 1.5,
                passed: report.groundedness >= self.min_triad_pass_score,
                explanation: format!(
                    "{}/{} output claims grounded in context",
                    report.claim_verifications.iter().filter(|c| c.grounded).count(),
                    report.claim_verifications.len()
                ),
            },
            CriterionScore {
                criterion_id: "answer_relevance".to_string(),
                score: report.answer_relevance,
                weight: 1.0,
                passed: report.answer_relevance >= self.min_triad_pass_score,
                explanation: format!("query topical alignment={:.3}", report.answer_relevance),
            },
        ];

        let mut evidence = Vec::new();
        for v in report.claim_verifications.iter().filter(|v| !v.grounded).take(3) {
            evidence.push(EvidenceSpan {
                source: "ungrounded_claim".to_string(),
                snippet: format!(
                    "{} (unsupported literals: {:?})",
                    v.claim, v.unsupported_literals
                ),
                start_offset: None,
                end_offset: None,
            });
        }

        let score = (precision_combined
            + report.context_recall
            + 1.5 * report.groundedness
            + report.answer_relevance)
            / 4.5;
        let passed = score + 1e-9 >= self.min_triad_pass_score
            && report.groundedness + 1e-9 >= self.min_triad_pass_score;

        Ok(GradeResult {
            grader_name: self.name.clone(),
            passed,
            score: score.clamp(0.0, 1.0),
            reason: format!(
                "RAG triad weighted={score:.3} (precision={precision_combined:.3}, recall={:.3}, groundedness={:.3}, relevance={:.3})",
                report.context_recall, report.groundedness, report.answer_relevance
            ),
            breakdown,
            evidence,
        })
    }
}

pub fn split_into_atomic_claims(text: &str) -> Vec<String> {
    let mut claims = Vec::new();
    for line in text.lines() {
        let cleaned = line
            .trim()
            .trim_start_matches(['-', '*', '•'])
            .trim();
        if cleaned.is_empty() {
            continue;
        }
        let mut start = 0usize;
        let chars: Vec<(usize, char)> = cleaned.char_indices().collect();
        for idx in 0..chars.len() {
            let (byte_pos, ch) = chars[idx];
            if matches!(ch, '.' | '!' | '?' | '。' | '！' | '？') {
                // Avoid splitting inside decimal numbers like `3.14`.
                let prev_digit = idx > 0 && chars[idx - 1].1.is_ascii_digit();
                let next_digit = idx + 1 < chars.len() && chars[idx + 1].1.is_ascii_digit();
                if prev_digit && next_digit {
                    continue;
                }
                let end = byte_pos + ch.len_utf8();
                let seg = cleaned[start..end].trim();
                if seg.chars().filter(|c| c.is_alphanumeric()).count() >= 4 {
                    claims.push(seg.to_owned());
                }
                start = end;
            }
        }
        if start < cleaned.len() {
            let tail = cleaned[start..].trim();
            if tail.chars().filter(|c| c.is_alphanumeric()).count() >= 4 {
                claims.push(tail.to_owned());
            }
        }
    }
    claims
}

fn verify_claim_against_chunks(
    claim: &str,
    chunks: &[RetrievedContextChunk],
    threshold: f64,
) -> ClaimVerification {
    if chunks.is_empty() {
        return ClaimVerification {
            claim: claim.to_owned(),
            support_score: 0.0,
            best_chunk_id: None,
            unsupported_literals: extract_salient_literals(claim),
            grounded: false,
        };
    }

    let claim_tokens = content_tokens(claim);
    let claim_bigrams = token_bigrams(&claim_tokens);
    let claim_literals = extract_salient_literals(claim);

    let full_context_lower: String = chunks
        .iter()
        .map(|c| c.text.to_lowercase())
        .collect::<Vec<_>>()
        .join("\n");
    let unsupported_literals: Vec<String> = claim_literals
        .into_iter()
        .filter(|lit| !full_context_lower.contains(&lit.to_lowercase()))
        .collect();

    let mut best_score = 0.0_f64;
    let mut best_id = None;

    for chunk in chunks {
        let chunk_tokens: BTreeSet<String> = content_tokens(&chunk.text).into_iter().collect();
        if claim_tokens.is_empty() {
            continue;
        }
        let tok_hits = claim_tokens
            .iter()
            .filter(|t| chunk_tokens.contains(*t))
            .count();
        let unigram_recall = tok_hits as f64 / claim_tokens.len() as f64;

        let chunk_tok_vec = content_tokens(&chunk.text);
        let chunk_bigrams: BTreeSet<(String, String)> =
            token_bigrams(&chunk_tok_vec).into_iter().collect();
        let bigram_recall = if claim_bigrams.is_empty() {
            unigram_recall
        } else {
            let b_hits = claim_bigrams
                .iter()
                .filter(|bg| chunk_bigrams.contains(*bg))
                .count();
            b_hits as f64 / claim_bigrams.len() as f64
        };

        let combined = 0.7 * unigram_recall + 0.3 * bigram_recall;
        if combined > best_score {
            best_score = combined;
            best_id = Some(chunk.chunk_id.clone());
        }
    }

    // Also allow multi-chunk synthesis across all chunks combined.
    let all_chunk_tokens: BTreeSet<String> = chunks
        .iter()
        .flat_map(|c| content_tokens(&c.text))
        .collect();
    if !claim_tokens.is_empty() {
        let union_hits = claim_tokens
            .iter()
            .filter(|t| all_chunk_tokens.contains(*t))
            .count();
        let union_recall = (union_hits as f64 / claim_tokens.len() as f64) * 0.9;
        best_score = best_score.max(union_recall);
    }

    let literal_penalty = if unsupported_literals.is_empty() {
        0.0
    } else {
        (0.35 * unsupported_literals.len() as f64).min(0.75)
    };
    let final_support = (best_score - literal_penalty).clamp(0.0, 1.0);
    let grounded = unsupported_literals.is_empty() && final_support + 1e-9 >= threshold;

    ClaimVerification {
        claim: claim.to_owned(),
        support_score: final_support,
        best_chunk_id: best_id,
        unsupported_literals,
        grounded,
    }
}

fn compute_context_precision(
    chunks: &[RetrievedContextChunk],
    prompt: &str,
    anchor: &str,
    rel_threshold: f64,
) -> (f64, f64) {
    if chunks.is_empty() {
        return (0.0, 0.0);
    }
    let anchor_tokens: BTreeSet<String> = content_tokens(anchor)
        .into_iter()
        .chain(content_tokens(prompt))
        .collect();
    if anchor_tokens.is_empty() {
        return (1.0, 1.0);
    }

    let mut gains = Vec::with_capacity(chunks.len());
    for chunk in chunks {
        let c_toks: BTreeSet<String> = content_tokens(&chunk.text).into_iter().collect();
        if c_toks.is_empty() {
            gains.push(0.0);
            continue;
        }
        let overlap = anchor_tokens.intersection(&c_toks).count();
        let precision_like = overlap as f64 / c_toks.len().min(anchor_tokens.len()).max(1) as f64;
        gains.push(precision_like.clamp(0.0, 1.0));
    }

    // MAP@K
    let mut relevant_seen = 0usize;
    let mut ap_sum = 0.0;
    for (idx, &g) in gains.iter().enumerate() {
        if g >= rel_threshold {
            relevant_seen += 1;
            ap_sum += relevant_seen as f64 / (idx + 1) as f64;
        }
    }
    let map_score = if relevant_seen == 0 {
        0.0
    } else {
        (ap_sum / relevant_seen as f64).clamp(0.0, 1.0)
    };

    // NDCG@K
    let dcg: f64 = gains
        .iter()
        .enumerate()
        .map(|(i, &g)| (2.0_f64.powf(g) - 1.0) / ((i + 2) as f64).log2())
        .sum();
    let mut ideal = gains.clone();
    ideal.sort_by(|a, b| b.total_cmp(a));
    let idcg: f64 = ideal
        .iter()
        .enumerate()
        .map(|(i, &g)| (2.0_f64.powf(g) - 1.0) / ((i + 2) as f64).log2())
        .sum();
    let ndcg = if idcg <= 1e-12 {
        0.0
    } else {
        (dcg / idcg).clamp(0.0, 1.0)
    };

    (map_score, ndcg)
}

fn compute_answer_relevance(prompt: &str, answer: &str) -> f64 {
    let trimmed = answer.trim();
    if trimmed.is_empty() {
        return 0.0;
    }
    let lower = trimmed.to_lowercase();
    let evasive = [
        "as an ai language model",
        "i cannot answer",
        "i don't have access",
        "no information provided",
    ]
    .iter()
    .any(|p| lower.contains(p));

    let q_toks = content_tokens(prompt);
    if q_toks.is_empty() {
        return if evasive { 0.3 } else { 1.0 };
    }
    let a_set: BTreeSet<String> = content_tokens(trimmed).into_iter().collect();
    let covered = q_toks.iter().filter(|t| a_set.contains(*t)).count();
    let coverage = covered as f64 / q_toks.len() as f64;
    let length_bonus = (a_set.len().min(12) as f64 / 12.0) * 0.35;
    let raw = (0.65 * coverage + length_bonus + 0.25).clamp(0.0, 1.0);
    if evasive { raw * 0.35 } else { raw }
}

fn content_tokens(text: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "the", "a", "an", "and", "or", "to", "of", "in", "on", "for", "with", "is", "are", "was",
        "were", "be", "been", "being", "that", "this", "it", "as", "at", "by", "from", "what",
        "which", "who", "how", "when", "where", "why", "can", "could", "should", "would", "please",
    ];
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|s| !s.is_empty())
        .map(str::to_lowercase)
        .filter(|s| s.chars().count() > 1 && !STOPWORDS.contains(&s.as_str()))
        .collect()
}

fn token_bigrams(tokens: &[String]) -> Vec<(String, String)> {
    if tokens.len() < 2 {
        return Vec::new();
    }
    tokens
        .windows(2)
        .map(|w| (w[0].clone(), w[1].clone()))
        .collect()
}

fn extract_salient_literals(claim: &str) -> Vec<String> {
    let re = Regex::new(r"\b(?:\d+(?:\.\d+)?%?|[A-Z]{1,4}-?\d{1,6})\b").expect("valid literal regex");
    re.find_iter(claim).map(|m| m.as_str().to_owned()).collect()
}
