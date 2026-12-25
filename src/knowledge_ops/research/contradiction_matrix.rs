//! Cross-Source Contradiction Matrix & Epistemic Adjudication Engine.
//!
//! Constructs a pairwise conflict matrix across extracted `CorroboratedClaimCluster`s,
//! classifies disagreements (`PolarityInversion`, `NumericDiscrepancy`,
//! `TemporalSupersession`, `ScopeDivergence`), computes statistical/credibility
//! adjudication verdicts, and generates targeted verification sub-questions when
//! genuine disputes remain unresolved.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    deterministic_digest_hex,
    research::{
        claim_extractor::{
            ClaimClusterId, ClaimPolarity, CorroboratedClaimCluster, NumericQuantity,
            predicate_jaccard, shares_metric_context,
        },
        question_tree::{DecompositionOrigin, QuestionIntent, QuestionNodeId, QuestionTree},
    },
};

/// Structural taxonomy of cross-source epistemic conflict.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ConflictKind {
    /// Direct affirmative vs. negative assertion on the same subject-predicate frame.
    PolarityInversion,
    /// Quantitative discrepancy exceeding tolerance within the same unit family & metric context.
    NumericDiscrepancy {
        value_a: f64,
        value_b: f64,
        unit_label: String,
        relative_divergence: f64,
    },
    /// Disagreement explained by newer empirical measurements superseding an older year anchor.
    TemporalSupersession {
        older_year: u16,
        newer_year: u16,
    },
    /// Apparent disagreement explained by distinct workload/environment scope qualifiers (e.g. WAN vs LAN).
    ScopeDivergence {
        scope_a: Vec<String>,
        scope_b: Vec<String>,
    },
}

/// Epistemic adjudication verdict over a detected conflict cell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResolutionVerdict {
    /// One side holds overwhelming independent credibility and corroboration advantage.
    OutlierDiscounted { preferred_cluster_id: ClaimClusterId },
    /// Newer primary evidence supersedes older dated claim without invalidating historical context.
    TemporalUpdatePreferred { preferred_cluster_id: ClaimClusterId },
    /// Both claims hold simultaneously under disjoint operational scopes (e.g., `p99 WAN` vs `median LAN`).
    ScopePartitioned,
    /// Credible sources genuinely disagree; requires explicit follow-up verification & dual reporting.
    UnresolvedDispute,
}

impl ResolutionVerdict {
    pub fn is_unresolved(&self) -> bool {
        matches!(self, Self::UnresolvedDispute)
    }
}

/// Single detected contradiction entry between two claim clusters.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContradictionCell {
    pub conflict_id: String,
    pub question_node_id: QuestionNodeId,
    pub subject_key: String,
    pub cluster_a_id: ClaimClusterId,
    pub cluster_b_id: ClaimClusterId,
    pub statement_a: String,
    pub statement_b: String,
    pub confidence_a: f64,
    pub confidence_b: f64,
    pub kind: ConflictKind,
    pub severity: f64,
    pub verdict: ResolutionVerdict,
    pub adjudication_rationale: String,
    pub suggested_verification_prompt: Option<String>,
}

/// Threshold configuration for cross-source contradiction detection and adjudication.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ContradictionConfig {
    /// Minimum predicate Jaccard overlap required to treat two clusters as addressing the same proposition.
    pub min_predicate_alignment: f64,
    /// Relative numeric divergence (`|a - b| / max(|a|, |b|)`) triggering a `NumericDiscrepancy`.
    pub numeric_conflict_threshold: f64,
    /// Posterior confidence margin required to discount a weak single-source outlier automatically.
    pub outlier_confidence_margin: f64,
    /// Year gap sufficient to adjudicate a conflict as `TemporalUpdatePreferred` when newer source is credible.
    pub temporal_supersession_min_years: u16,
}

impl Default for ContradictionConfig {
    fn default() -> Self {
        Self {
            min_predicate_alignment: 0.42,
            numeric_conflict_threshold: 0.20,
            outlier_confidence_margin: 0.28,
            temporal_supersession_min_years: 2,
        }
    }
}

/// Complete cross-source contradiction matrix across a research session.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ContradictionMatrix {
    pub config: ContradictionConfig,
    pub cells: Vec<ContradictionCell>,
    /// Lookup from `ClaimClusterId` -> indices into `self.cells`.
    cluster_index: BTreeMap<ClaimClusterId, Vec<usize>>,
}

impl ContradictionMatrix {
    pub fn new(config: ContradictionConfig) -> Self {
        Self {
            config,
            cells: Vec::new(),
            cluster_index: BTreeMap::new(),
        }
    }

    /// Builds or refreshes the full pairwise contradiction matrix across `clusters`.
    /// Passing `claim_scopes` allows scope-qualifier partitioning (e.g., `WAN` vs `LAN`).
    pub fn build(
        config: ContradictionConfig,
        clusters: &[CorroboratedClaimCluster],
        cluster_scopes: &BTreeMap<ClaimClusterId, BTreeSet<String>>,
    ) -> Self {
        let mut matrix = Self::new(config);

        for i in 0..clusters.len() {
            for j in (i + 1)..clusters.len() {
                let ca = &clusters[i];
                let cb = &clusters[j];
                if ca.subject_key != cb.subject_key {
                    continue;
                }
                let pred_overlap =
                    predicate_jaccard(&ca.predicate_signature, &cb.predicate_signature);
                if pred_overlap < matrix.config.min_predicate_alignment {
                    continue;
                }

                let scopes_a = cluster_scopes.get(&ca.cluster_id);
                let scopes_b = cluster_scopes.get(&cb.cluster_id);

                if let Some(cell) = matrix.evaluate_pair(ca, cb, pred_overlap, scopes_a, scopes_b) {
                    let idx = matrix.cells.len();
                    matrix
                        .cluster_index
                        .entry(ca.cluster_id.clone())
                        .or_default()
                        .push(idx);
                    matrix
                        .cluster_index
                        .entry(cb.cluster_id.clone())
                        .or_default()
                        .push(idx);
                    matrix.cells.push(cell);
                }
            }
        }

        matrix.cells.sort_by(|a, b| {
            b.severity
                .partial_cmp(&a.severity)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        // Rebuild index after sorting
        matrix.cluster_index.clear();
        for (idx, cell) in matrix.cells.iter().enumerate() {
            matrix
                .cluster_index
                .entry(cell.cluster_a_id.clone())
                .or_default()
                .push(idx);
            matrix
                .cluster_index
                .entry(cell.cluster_b_id.clone())
                .or_default()
                .push(idx);
        }

        matrix
    }

    pub fn unresolved_cells(&self) -> Vec<&ContradictionCell> {
        self.cells
            .iter()
            .filter(|c| c.verdict.is_unresolved())
            .collect()
    }

    pub fn unresolved_count_for_node(&self, node_id: &str) -> usize {
        self.cells
            .iter()
            .filter(|c| c.question_node_id == node_id && c.verdict.is_unresolved())
            .count()
    }

    pub fn conflicts_for_cluster(&self, cluster_id: &str) -> Vec<&ContradictionCell> {
        self.cluster_index
            .get(cluster_id)
            .map(|indices| indices.iter().filter_map(|&i| self.cells.get(i)).collect())
            .unwrap_or_default()
    }

    /// Fraction of all detected contradictions that have been cleanly adjudicated (`[0.0, 1.0]`).
    pub fn resolution_ratio(&self) -> f64 {
        if self.cells.is_empty() {
            return 1.0;
        }
        let resolved = self
            .cells
            .iter()
            .filter(|c| !c.verdict.is_unresolved())
            .count() as f64;
        resolved / (self.cells.len() as f64)
    }

    /// Spawns child verification questions into `tree` for unresolved high-severity contradictions.
    pub fn spawn_verification_subquestions(
        &self,
        tree: &mut QuestionTree,
        max_spawns: usize,
    ) -> Vec<QuestionNodeId> {
        let mut spawned = Vec::new();
        for cell in self.unresolved_cells() {
            if spawned.len() >= max_spawns {
                break;
            }
            let Some(ref prompt) = cell.suggested_verification_prompt else {
                continue;
            };
            if let Ok(Some(child_id)) = tree.spawn_child(
                &cell.question_node_id,
                prompt,
                QuestionIntent::CounterEvidence,
                DecompositionOrigin::ContradictionAdjudication {
                    conflict_id: cell.conflict_id.clone(),
                },
                (1.0 + 0.4 * cell.severity).min(1.6),
            ) {
                spawned.push(child_id);
            }
        }
        spawned
    }

    fn evaluate_pair(
        &self,
        ca: &CorroboratedClaimCluster,
        cb: &CorroboratedClaimCluster,
        pred_overlap: f64,
        scopes_a: Option<&BTreeSet<String>>,
        scopes_b: Option<&BTreeSet<String>>,
    ) -> Option<ContradictionCell> {
        let polarity_flip = matches!(
            (ca.dominant_polarity, cb.dominant_polarity),
            (ClaimPolarity::Affirmative, ClaimPolarity::Negative)
                | (ClaimPolarity::Negative, ClaimPolarity::Affirmative)
        );

        let numeric_conflict = find_largest_numeric_discrepancy(
            &ca.representative_quantities,
            &cb.representative_quantities,
            self.config.numeric_conflict_threshold,
        );

        if !polarity_flip && numeric_conflict.is_none() {
            return None;
        }

        // Check whether disjoint operational scopes or temporal supersession explain the divergence
        let disjoint_scopes = check_disjoint_scopes(scopes_a, scopes_b);
        let temporal_gap = match (ca.latest_year_anchor, cb.latest_year_anchor) {
            (Some(ya), Some(yb)) if ya.abs_diff(yb) >= self.config.temporal_supersession_min_years => {
                Some((ya.min(yb), ya.max(yb)))
            }
            _ => None,
        };

        let kind = if let Some((sa, sb)) = disjoint_scopes {
            ConflictKind::ScopeDivergence {
                scope_a: sa,
                scope_b: sb,
            }
        } else if let Some((old_y, new_y)) = temporal_gap {
            ConflictKind::TemporalSupersession {
                older_year: old_y,
                newer_year: new_y,
            }
        } else if let Some((va, vb, unit_label, rel_div)) = numeric_conflict {
            ConflictKind::NumericDiscrepancy {
                value_a: va,
                value_b: vb,
                unit_label,
                relative_divergence: rel_div,
            }
        } else {
            ConflictKind::PolarityInversion
        };

        let min_conf = ca.posterior_confidence.min(cb.posterior_confidence);
        let conf_diff = (ca.posterior_confidence - cb.posterior_confidence).abs();
        let severity = (pred_overlap * (0.50 + 0.50 * min_conf)).clamp(0.10, 1.0);

        let (verdict, rationale, verification_prompt) = self.adjudicate(ca, cb, &kind, conf_diff);

        let conflict_id = format!(
            "cnf-{}",
            deterministic_digest_hex(&format!("{}:{}", ca.cluster_id, cb.cluster_id), 10)
        );

        Some(ContradictionCell {
            conflict_id,
            question_node_id: ca.question_node_id.clone(),
            subject_key: ca.subject_key.clone(),
            cluster_a_id: ca.cluster_id.clone(),
            cluster_b_id: cb.cluster_id.clone(),
            statement_a: ca.canonical_statement.clone(),
            statement_b: cb.canonical_statement.clone(),
            confidence_a: ca.posterior_confidence,
            confidence_b: cb.posterior_confidence,
            kind,
            severity,
            verdict,
            adjudication_rationale: rationale,
            suggested_verification_prompt: verification_prompt,
        })
    }

    fn adjudicate(
        &self,
        ca: &CorroboratedClaimCluster,
        cb: &CorroboratedClaimCluster,
        kind: &ConflictKind,
        conf_diff: f64,
    ) -> (ResolutionVerdict, String, Option<String>) {
        match kind {
            ConflictKind::ScopeDivergence { scope_a, scope_b } => (
                ResolutionVerdict::ScopePartitioned,
                format!(
                    "Apparent conflict partitioned across distinct workload scopes ({} vs {}).",
                    scope_a.join("/"),
                    scope_b.join("/")
                ),
                None,
            ),
            ConflictKind::TemporalSupersession {
                older_year,
                newer_year,
            } => {
                let newer_cluster = if ca.latest_year_anchor == Some(*newer_year) {
                    ca
                } else {
                    cb
                };
                if newer_cluster.posterior_confidence >= 0.55 {
                    (
                        ResolutionVerdict::TemporalUpdatePreferred {
                            preferred_cluster_id: newer_cluster.cluster_id.clone(),
                        },
                        format!(
                            "Newer {newer_year} evidence supersedes {older_year} baseline measurement."
                        ),
                        None,
                    )
                } else {
                    let prompt = format!(
                        "Verify whether {newer_year} update for {} genuinely supersedes {older_year} measurements using primary sources.",
                        ca.subject_key
                    );
                    (
                        ResolutionVerdict::UnresolvedDispute,
                        format!(
                            "Newer {newer_year} claim has low corroboration ({:.0}%) against {older_year} baseline.",
                            newer_cluster.posterior_confidence * 100.0
                        ),
                        Some(prompt),
                    )
                }
            }
            _ => {
                let (stronger, weaker) = if ca.posterior_confidence >= cb.posterior_confidence {
                    (ca, cb)
                } else {
                    (cb, ca)
                };
                let indep_advantage = stronger
                    .independent_syndication_clusters
                    .len()
                    .saturating_sub(weaker.independent_syndication_clusters.len());

                if conf_diff >= self.config.outlier_confidence_margin
                    || (indep_advantage >= 2 && weaker.independent_syndication_clusters.len() <= 1)
                {
                    (
                        ResolutionVerdict::OutlierDiscounted {
                            preferred_cluster_id: stronger.cluster_id.clone(),
                        },
                        format!(
                            "Preferred cluster backed by {} independent source(s) ({:.0}% confidence) over single-source outlier ({:.0}%).",
                            stronger.independent_syndication_clusters.len(),
                            stronger.posterior_confidence * 100.0,
                            weaker.posterior_confidence * 100.0
                        ),
                        None,
                    )
                } else {
                    let topic = stronger
                        .predicate_signature
                        .iter()
                        .take(4)
                        .cloned()
                        .collect::<Vec<_>>()
                        .join(" ");
                    let prompt = format!(
                        "Resolve conflicting primary evidence regarding {} ({}) between competing findings.",
                        ca.subject_key, topic
                    );
                    (
                        ResolutionVerdict::UnresolvedDispute,
                        format!(
                            "Comparable epistemic weight ({:.0}% vs {:.0}%); requires primary-source tie-breaker.",
                            ca.posterior_confidence * 100.0,
                            cb.posterior_confidence * 100.0
                        ),
                        Some(prompt),
                    )
                }
            }
        }
    }
}

fn find_largest_numeric_discrepancy(
    qa_list: &[NumericQuantity],
    qb_list: &[NumericQuantity],
    threshold: f64,
) -> Option<(f64, f64, String, f64)> {
    let mut worst: Option<(f64, f64, String, f64)> = None;
    for qa in qa_list {
        for qb in qb_list {
            if qa.family != qb.family || !shares_metric_context(qa, qb) {
                continue;
            }
            let denom = qa.canonical_value.abs().max(qb.canonical_value.abs()).max(1e-9);
            let rel_div = (qa.canonical_value - qb.canonical_value).abs() / denom;
            if rel_div > threshold && worst.as_ref().is_none_or(|w| rel_div > w.3) {
                let unit_label = if qa.raw_unit.is_empty() {
                    format!("{:?}", qa.family)
                } else {
                    qa.raw_unit.clone()
                };
                worst = Some((qa.canonical_value, qb.canonical_value, unit_label, rel_div));
            }
        }
    }
    worst
}

fn check_disjoint_scopes(
    scopes_a: Option<&BTreeSet<String>>,
    scopes_b: Option<&BTreeSet<String>>,
) -> Option<(Vec<String>, Vec<String>)> {
    let (Some(sa), Some(sb)) = (scopes_a, scopes_b) else {
        return None;
    };
    if sa.is_empty() || sb.is_empty() {
        return None;
    }
    // Antonymic operational pairs that legitimately partition metrics
    const DISJOINT_PAIRS: &[(&str, &str)] = &[
        ("wan", "lan"),
        ("single-node", "multi-region"),
        ("read-heavy", "write-heavy"),
        ("p99", "median"),
        ("cold-start", "in-memory"),
    ];
    for &(x, y) in DISJOINT_PAIRS {
        if (sa.contains(x) && sb.contains(y) && !sa.contains(y) && !sb.contains(x))
            || (sa.contains(y) && sb.contains(x) && !sa.contains(x) && !sb.contains(y))
        {
            return Some((sa.iter().cloned().collect(), sb.iter().cloned().collect()));
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::research::claim_extractor::{ClaimModality, UnitFamily};

    fn make_cluster(
        id: &str,
        stmt: &str,
        polarity: ClaimPolarity,
        val_ms: Option<f64>,
        year: Option<u16>,
        conf: f64,
        syn_count: usize,
    ) -> CorroboratedClaimCluster {
        let syns: BTreeSet<String> = (0..syn_count).map(|i| format!("syn-{id}-{i}")).collect();
        let doms: BTreeSet<String> = (0..syn_count).map(|i| format!("dom{i}.org")).collect();
        let quantities = val_ms
            .into_iter()
            .map(|v| NumericQuantity {
                raw_value: v,
                raw_unit: "ms".into(),
                canonical_value: v,
                family: UnitFamily::DurationMillis,
                metric_context: vec!["commit".into(), "latency".into()],
            })
            .collect();
        CorroboratedClaimCluster {
            cluster_id: id.into(),
            question_node_id: "q-1".into(),
            canonical_statement: stmt.into(),
            subject_key: "raft".into(),
            predicate_signature: vec!["commit".into(), "latency".into(), "replication".into()],
            dominant_polarity: polarity,
            modality: ClaimModality::NumericMeasurement,
            member_claim_ids: vec![format!("m-{id}")],
            supporting_passage_ids: vec![format!("p-{id}")],
            supporting_doc_ids: vec![format!("d-{id}")],
            independent_domains: doms,
            independent_syndication_clusters: syns,
            representative_quantities: quantities,
            latest_year_anchor: year,
            posterior_confidence: conf,
        }
    }

    #[test]
    fn detects_unresolved_numeric_dispute_and_adjudicates_temporal_supersession() {
        let c1 = make_cluster("c1", "Raft commit latency is 14 ms.", ClaimPolarity::Affirmative, Some(14.0), Some(2025), 0.78, 2);
        let c2 = make_cluster("c2", "Raft commit latency is 62 ms.", ClaimPolarity::Affirmative, Some(62.0), Some(2025), 0.76, 2);

        let mat = ContradictionMatrix::build(ContradictionConfig::default(), &[c1, c2], &BTreeMap::new());
        assert_eq!(mat.cells.len(), 1);
        assert_eq!(mat.cells[0].verdict, ResolutionVerdict::UnresolvedDispute);
        assert!(mat.cells[0].suggested_verification_prompt.is_some());

        // Temporal supersession case: 2022 vs 2026
        let old_c = make_cluster("old", "Raft commit latency is 48 ms in 2022.", ClaimPolarity::Affirmative, Some(48.0), Some(2022), 0.70, 1);
        let new_c = make_cluster("new", "Raft commit latency is 15 ms in 2026.", ClaimPolarity::Affirmative, Some(15.0), Some(2026), 0.82, 2);
        let mat_temp = ContradictionMatrix::build(ContradictionConfig::default(), &[old_c, new_c], &BTreeMap::new());
        assert_eq!(mat_temp.cells.len(), 1);
        assert!(matches!(
            mat_temp.cells[0].verdict,
            ResolutionVerdict::TemporalUpdatePreferred { ref preferred_cluster_id } if preferred_cluster_id == "new"
        ));
    }
}
