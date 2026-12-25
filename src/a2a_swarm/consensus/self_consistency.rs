//! Chain-of-Thought Self-Consistency & Semantic Answer Clusterer (`SelfConsistencyClusterer`) —
//! Canonical Answer Extraction, Threshold-Medoid Clustering, Shannon Entropy Uncertainty
//! Quantification, and Adaptive Early-Stopping Rules.

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::consensus::{CandidateProposal, ConsensusDiagnostics, hybrid_text_similarity};
use crate::a2a_swarm::error::{A2aError, A2aResult};

/// Strategy for extracting the canonical Comparable Answer from a free-form reasoning trace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AnswerExtractionMode {
    /// Extracts `\boxed{...}` or `FINAL_ANSWER: ...` markers if present, falling back to the last
    /// non-empty line.
    StructuredMarkerOrLastLine,
    /// Extracts a specific top-level field from a JSON block inside the response.
    JsonField {
        /// Key name to extract (e.g., `"answer"`, `"verdict"`).
        key: String,
    },
    /// Clusters over the entire normalized proposal text.
    FullNormalizedText,
}

impl AnswerExtractionMode {
    /// Extracts and normalizes the comparable answer key from `raw_content`.
    pub fn extract(&self, raw_content: &str) -> String {
        match self {
            Self::StructuredMarkerOrLastLine => {
                if let Some(boxed) = extract_latex_boxed(raw_content) {
                    return normalize_answer_key(&boxed);
                }
                for line in raw_content.lines().rev() {
                    let trimmed = line.trim();
                    let upper = trimmed.to_ascii_uppercase();
                    for prefix in ["FINAL_ANSWER:", "FINAL ANSWER:", "ANSWER:", "VERDICT:"] {
                        if let Some(pos) = upper.rfind(prefix) {
                            let val = &trimmed[pos + prefix.len()..];
                            return normalize_answer_key(val);
                        }
                    }
                }
                let fallback = raw_content
                    .lines()
                    .rev()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or(raw_content);
                normalize_answer_key(fallback)
            }
            Self::JsonField { key } => {
                let candidate_json = extract_json_object_slice(raw_content).unwrap_or(raw_content);
                if let Ok(val) = serde_json::from_str::<serde_json::Value>(candidate_json)
                    && let Some(field) = val.get(key)
                {
                    return match field {
                        serde_json::Value::String(s) => normalize_answer_key(s),
                        other => normalize_answer_key(&other.to_string()),
                    };
                }
                normalize_answer_key(raw_content)
            }
            Self::FullNormalizedText => normalize_answer_key(raw_content),
        }
    }
}

/// Equivalence cluster of semantically consistent [`CandidateProposal`]s.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticAnswerCluster {
    /// Zero-based rank index after sorting clusters by total confidence mass.
    pub cluster_id: usize,
    /// Normalized canonical answer string of the medoid representative.
    pub canonical_answer: String,
    /// Medoid proposal ID (member with maximum average intra-cluster similarity * confidence).
    pub medoid_proposal_id: String,
    /// Full content of the medoid proposal.
    pub medoid_content: String,
    /// IDs of all proposals assigned to this cluster.
    pub member_proposal_ids: Vec<String>,
    /// Unweighted sample count (`member_proposal_ids.len()`).
    pub vote_count: usize,
    /// Sum of confidence scores across cluster members.
    pub confidence_mass: f64,
    /// Normalized probability share `confidence_mass / total_mass` in `[0.0, 1.0]`.
    pub probability_share: f64,
    /// Average pairwise similarity among members of this cluster.
    pub intra_cluster_cohesion: f64,
}

/// Result produced by [`SelfConsistencyClusterer::cluster_proposals`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfConsistencyReport {
    /// Winning (highest confidence-weighted mass) cluster.
    pub winning_cluster: SemanticAnswerCluster,
    /// All formed equivalence clusters sorted descending by `confidence_mass`.
    pub clusters: Vec<SemanticAnswerCluster>,
    /// Probability margin (`p_winner - p_runner_up`) in `[0.0, 1.0]`.
    pub plurality_margin: f64,
    /// Entropy and agreement diagnostics across the cluster distribution.
    pub diagnostics: ConsensusDiagnostics,
}

/// Configuration for [`SelfConsistencyClusterer`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SelfConsistencyConfig {
    /// Answer extraction rule applied prior to clustering.
    pub extraction_mode: AnswerExtractionMode,
    /// Minimum [`hybrid_text_similarity`] in `(0.0, 1.0]` required to merge a sample into an
    /// existing cluster's medoid.
    pub similarity_threshold: f64,
    /// Whether cluster ranking weights samples by `proposal.score` (`true`) or uniform `1.0` (`false`).
    pub weight_by_confidence: bool,
    /// Minimum samples required before [`SelfConsistencyClusterer::should_stop_early`] may return `true`.
    pub min_samples_before_stop: usize,
    /// Plurality probability margin over runner-up required for adaptive early stopping.
    pub early_stop_margin: f64,
}

impl Default for SelfConsistencyConfig {
    fn default() -> Self {
        Self {
            extraction_mode: AnswerExtractionMode::StructuredMarkerOrLastLine,
            similarity_threshold: 0.76,
            weight_by_confidence: true,
            min_samples_before_stop: 3,
            early_stop_margin: 0.45,
        }
    }
}

/// Clusters multi-sample / multi-agent reasoning traces into semantic equivalence classes and
/// quantifies epistemic uncertainty via Shannon entropy.
#[derive(Debug, Clone)]
pub struct SelfConsistencyClusterer {
    config: SelfConsistencyConfig,
}

impl SelfConsistencyClusterer {
    /// Creates a new [`SelfConsistencyClusterer`].
    pub fn new(config: SelfConsistencyConfig) -> Self {
        Self { config }
    }

    /// Returns `true` when incremental samples `proposals` have already achieved a decisive
    /// plurality lead (`plurality_margin >= early_stop_margin` with `len >= min_samples_before_stop`).
    pub fn should_stop_early(&self, proposals: &[CandidateProposal]) -> bool {
        if proposals.len() < self.config.min_samples_before_stop.max(2) {
            return false;
        }
        let Ok(report) = self.cluster_proposals(proposals) else {
            return false;
        };
        report.plurality_margin >= self.config.early_stop_margin
    }

    /// Partitions `proposals` into semantic clusters, selects the medoid representative per cluster,
    /// and computes Shannon entropy & agreement certainty.
    pub fn cluster_proposals(
        &self,
        proposals: &[CandidateProposal],
    ) -> A2aResult<SelfConsistencyReport> {
        if proposals.is_empty() {
            return Err(A2aError::Consensus(
                "cannot run SelfConsistencyClusterer on zero proposals".to_owned(),
            ));
        }

        let extracted_keys: Vec<String> = proposals
            .iter()
            .map(|p| self.config.extraction_mode.extract(&p.content))
            .collect();

        let threshold = self.config.similarity_threshold.clamp(0.05, 1.0);
        // Each working bucket holds indices into `proposals`.
        let mut buckets: Vec<Vec<usize>> = Vec::new();

        for idx in 0..proposals.len() {
            let key = &extracted_keys[idx];
            let mut best_bucket: Option<(usize, f64)> = None;

            for (b_idx, members) in buckets.iter().enumerate() {
                let rep_idx = members[0];
                let sim = hybrid_text_similarity(key, &extracted_keys[rep_idx]);
                if sim >= threshold && best_bucket.as_ref().is_none_or(|(_, b_sim)| sim > *b_sim) {
                    best_bucket = Some((b_idx, sim));
                }
            }

            if let Some((target_b, _)) = best_bucket {
                buckets[target_b].push(idx);
            } else {
                buckets.push(vec![idx]);
            }
        }

        let weights: Vec<f64> = proposals
            .iter()
            .map(|p| {
                if self.config.weight_by_confidence {
                    p.score.clamp(0.01, 1.0)
                } else {
                    1.0
                }
            })
            .collect();
        let total_mass: f64 = weights.iter().sum::<f64>().max(1e-9);

        let mut clusters: Vec<SemanticAnswerCluster> = buckets
            .into_iter()
            .map(|members| {
                let (medoid_idx, cohesion) =
                    select_medoid(&members, &extracted_keys, &weights);
                let mass: f64 = members.iter().map(|&i| weights[i]).sum();
                SemanticAnswerCluster {
                    cluster_id: 0,
                    canonical_answer: extracted_keys[medoid_idx].clone(),
                    medoid_proposal_id: proposals[medoid_idx].proposal_id.clone(),
                    medoid_content: proposals[medoid_idx].content.clone(),
                    member_proposal_ids: members
                        .iter()
                        .map(|&i| proposals[i].proposal_id.clone())
                        .collect(),
                    vote_count: members.len(),
                    confidence_mass: mass,
                    probability_share: (mass / total_mass).clamp(0.0, 1.0),
                    intra_cluster_cohesion: cohesion,
                }
            })
            .collect();

        clusters.sort_by(|a, b| {
            b.confidence_mass
                .partial_cmp(&a.confidence_mass)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.vote_count.cmp(&a.vote_count))
        });
        for (rank, c) in clusters.iter_mut().enumerate() {
            c.cluster_id = rank;
        }

        let mut entropy_bits = 0.0;
        for c in &clusters {
            let p = c.probability_share;
            if p > 1e-12 {
                entropy_bits -= p * p.log2();
            }
        }
        let max_entropy = if proposals.len() > 1 {
            (proposals.len() as f64).log2()
        } else {
            1.0
        };
        let agreement_certainty = if proposals.len() <= 1 {
            1.0
        } else {
            (1.0 - (entropy_bits / max_entropy)).clamp(0.0, 1.0)
        };

        let p_first = clusters[0].probability_share;
        let p_second = clusters.get(1).map_or(0.0, |c| c.probability_share);
        let plurality_margin = (p_first - p_second).clamp(0.0, 1.0);

        let all_keys_refs: Vec<&str> = extracted_keys.iter().map(String::as_str).collect();
        let mean_sim = crate::a2a_swarm::consensus::mean_pairwise_text_similarity(&all_keys_refs);

        Ok(SelfConsistencyReport {
            winning_cluster: clusters[0].clone(),
            clusters,
            plurality_margin,
            diagnostics: ConsensusDiagnostics {
                mean_pairwise_similarity: mean_sim,
                shannon_entropy_bits: entropy_bits,
                agreement_certainty,
                rounds_executed: 1,
                early_stopped: false,
            },
        })
    }
}

fn select_medoid(
    members: &[usize],
    extracted_keys: &[String],
    weights: &[f64],
) -> (usize, f64) {
    if members.len() == 1 {
        return (members[0], 1.0);
    }
    let mut best_member = members[0];
    let mut best_centrality = f64::NEG_INFINITY;
    let mut pair_sim_sum = 0.0;
    let mut pair_count = 0_usize;

    for (pos_a, &idx_a) in members.iter().enumerate() {
        let mut weighted_sim = 0.0;
        for (pos_b, &idx_b) in members.iter().enumerate() {
            let sim = if idx_a == idx_b {
                1.0
            } else {
                hybrid_text_similarity(&extracted_keys[idx_a], &extracted_keys[idx_b])
            };
            weighted_sim += sim * weights[idx_b];
            if pos_b > pos_a {
                pair_sim_sum += sim;
                pair_count += 1;
            }
        }
        let centrality = weighted_sim * (0.85 + 0.15 * weights[idx_a]);
        if centrality > best_centrality {
            best_centrality = centrality;
            best_member = idx_a;
        }
    }

    let cohesion = if pair_count == 0 {
        1.0
    } else {
        (pair_sim_sum / pair_count as f64).clamp(0.0, 1.0)
    };
    (best_member, cohesion)
}

fn extract_latex_boxed(text: &str) -> Option<String> {
    let marker = "\\boxed{";
    let start = text.rfind(marker)? + marker.len();
    let mut depth = 1_usize;
    let mut out = String::new();
    for ch in text[start..].chars() {
        match ch {
            '{' => {
                depth += 1;
                out.push(ch);
            }
            '}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(out);
                }
                out.push(ch);
            }
            _ => out.push(ch),
        }
    }
    None
}

fn extract_json_object_slice(text: &str) -> Option<&str> {
    let first = text.find('{')?;
    let last = text.rfind('}')?;
    (last >= first).then_some(&text[first..=last])
}

fn normalize_answer_key(raw: &str) -> String {
    raw.trim()
        .trim_matches(|c: char| matches!(c, '`' | '"' | '\'' | '.' | ';'))
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_ascii_lowercase()
}
