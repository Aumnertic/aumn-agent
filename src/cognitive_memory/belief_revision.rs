//! AGM-Inspired Contradiction Detector & Belief-Revision Resolver across Bi-Temporal Knowledge
//! Graph Assertions and Pinned Core Memory Blocks (`CoreMemoryBank`).

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::core_blocks::CoreMemoryBank;
use super::edit_journal::CoreEditJournal;
use super::graph_types::{
    EntityId, EpisodeSourceKind, FactAssertion, FactAssertionId, FactPolarity, PredicateCardinality,
};
use super::temporal_graph::{BiTemporalKnowledgeGraph, normalize_predicate};
use super::types::{CognitiveMemoryError, current_epoch_ms};

/// Taxonomy of belief contradictions detected across Knowledge Graph edges and Core Memory lines.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContradictionKind {
    /// Two active assertions share `(subject, predicate, object)` with opposite `FactPolarity`.
    DirectPolarityClash,
    /// Two active affirmative assertions share `(subject, functional_predicate)` with distinct objects.
    FunctionalCardinalityClash,
    /// Two active affirmative assertions share `(subject, object)` across mutually exclusive predicates
    /// (e.g., `prefers` vs `avoids`, `enables` vs `disables`).
    MutuallyExclusivePredicates {
        predicate_a: String,
        predicate_b: String,
    },
    /// Two lines inside the same Core Memory block assign conflicting values to the same `Key: Value` slot.
    CoreBlockSlotClash {
        block_label: String,
        slot_key: String,
    },
}

/// Detected contradiction between two active Knowledge Graph assertions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GraphContradiction {
    pub contradiction_id: String,
    pub kind: ContradictionKind,
    pub subject_id: EntityId,
    pub fact_a: FactAssertionId,
    pub fact_b: FactAssertionId,
    pub entrenchment_a: f64,
    pub entrenchment_b: f64,
    pub description: String,
}

/// Detected conflicting `Key: Value` lines inside a pinned Core Memory block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreBlockContradiction {
    pub block_label: String,
    pub slot_key: String,
    pub older_line: String,
    pub newer_line: String,
}

/// Policy governing how AGM belief contraction selects the surviving assertion during a clash.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BeliefRevisionPolicy {
    /// Scores epistemic entrenchment from provenance source authority, confidence, evidence count, and recency.
    EpistemicEntrenchmentWeighted,
    /// Always prefers the assertion with the newer `valid_from_ms` / `recorded_at_ms`.
    StrictTemporalRecency,
    /// Detecting-only audit mode: reports contradictions without mutating graph or Core Memory.
    AuditReportOnly,
}

/// Immutable audit record emitted when `BeliefRevisionResolver` resolves a contradiction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BeliefRevisionAuditRecord {
    pub revision_id: String,
    pub kind: ContradictionKind,
    pub surviving_id: String,
    pub retracted_id: String,
    pub surviving_entrenchment: f64,
    pub retracted_entrenchment: f64,
    pub rationale: String,
    pub resolved_at_ms: i64,
}

/// Complete report returned by a belief-revision scan and resolution sweep.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct BeliefRevisionReport {
    pub detected_graph_contradictions: Vec<GraphContradiction>,
    pub detected_core_contradictions: Vec<CoreBlockContradiction>,
    pub audit_records: Vec<BeliefRevisionAuditRecord>,
    pub invalidated_fact_ids: Vec<FactAssertionId>,
    pub repaired_core_blocks: Vec<String>,
}

/// AGM-inspired Belief-Revision Resolver maintaining symmetric exclusive-predicate rules and
/// revision audit history.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BeliefRevisionResolver {
    policy: BeliefRevisionPolicy,
    exclusive_predicates: BTreeMap<String, BTreeSet<String>>,
    audit_history: Vec<BeliefRevisionAuditRecord>,
}

impl Default for BeliefRevisionResolver {
    fn default() -> Self {
        Self::new(BeliefRevisionPolicy::EpistemicEntrenchmentWeighted)
    }
}

impl BeliefRevisionResolver {
    pub fn new(policy: BeliefRevisionPolicy) -> Self {
        let mut resolver = Self {
            policy,
            exclusive_predicates: BTreeMap::new(),
            audit_history: Vec::new(),
        };
        for (a, b) in [
            ("prefers", "avoids"),
            ("prefers", "dislikes"),
            ("likes", "dislikes"),
            ("enables", "disables"),
            ("allows", "forbids"),
            ("uses", "deprecated"),
            ("requires", "forbids"),
            ("supports", "conflicts_with"),
        ] {
            resolver.register_mutually_exclusive_predicates(a, b);
        }
        resolver
    }

    pub fn policy(&self) -> BeliefRevisionPolicy {
        self.policy
    }

    pub fn set_policy(&mut self, policy: BeliefRevisionPolicy) {
        self.policy = policy;
    }

    pub fn audit_history(&self) -> &[BeliefRevisionAuditRecord] {
        &self.audit_history
    }

    /// Registers a symmetric pair of mutually exclusive predicates `(pred_a, pred_b)`.
    pub fn register_mutually_exclusive_predicates(&mut self, pred_a: &str, pred_b: &str) {
        let na = normalize_predicate(pred_a);
        let nb = normalize_predicate(pred_b);
        if !na.is_empty() && !nb.is_empty() && na != nb {
            self.exclusive_predicates
                .entry(na.clone())
                .or_default()
                .insert(nb.clone());
            self.exclusive_predicates.entry(nb).or_default().insert(na);
        }
    }

    /// Scans `graph` for all active polarity, functional cardinality, and mutually-exclusive-predicate
    /// contradictions without mutating state.
    pub fn detect_graph_contradictions(
        &self,
        graph: &BiTemporalKnowledgeGraph,
        now_ms: i64,
    ) -> Vec<GraphContradiction> {
        let active_facts: Vec<&FactAssertion> = graph
            .list_facts()
            .into_iter()
            .filter(|f| f.temporal.is_transaction_active())
            .collect();

        let mut by_subject: BTreeMap<&EntityId, Vec<&FactAssertion>> = BTreeMap::new();
        for f in &active_facts {
            by_subject.entry(&f.subject_id).or_default().push(f);
        }

        let mut detected = Vec::new();
        let mut seen_pairs: BTreeSet<(FactAssertionId, FactAssertionId)> = BTreeSet::new();

        for (subj_id, facts) in by_subject {
            for i in 0..facts.len() {
                for j in (i + 1)..facts.len() {
                    let fa = facts[i];
                    let fb = facts[j];
                    if !intervals_overlap(fa, fb) {
                        continue;
                    }

                    let ordered_pair = if fa.id <= fb.id {
                        (fa.id.clone(), fb.id.clone())
                    } else {
                        (fb.id.clone(), fa.id.clone())
                    };
                    if seen_pairs.contains(&ordered_pair) {
                        continue;
                    }

                    let same_pred = fa.predicate == fb.predicate;
                    let same_obj = fa.object.canonical_key() == fb.object.canonical_key();

                    let conflict_kind = if same_pred && same_obj && fa.polarity != fb.polarity {
                        Some(ContradictionKind::DirectPolarityClash)
                    } else if same_pred
                        && !same_obj
                        && fa.polarity == FactPolarity::Affirmative
                        && fb.polarity == FactPolarity::Affirmative
                        && (fa.cardinality == PredicateCardinality::FunctionalSingle
                            || fb.cardinality == PredicateCardinality::FunctionalSingle)
                    {
                        Some(ContradictionKind::FunctionalCardinalityClash)
                    } else if !same_pred
                        && same_obj
                        && fa.polarity == FactPolarity::Affirmative
                        && fb.polarity == FactPolarity::Affirmative
                        && self.are_predicates_exclusive(&fa.predicate, &fb.predicate)
                    {
                        Some(ContradictionKind::MutuallyExclusivePredicates {
                            predicate_a: fa.predicate.clone(),
                            predicate_b: fb.predicate.clone(),
                        })
                    } else {
                        None
                    };

                    if let Some(kind) = conflict_kind {
                        seen_pairs.insert(ordered_pair);
                        let ent_a = compute_epistemic_entrenchment(fa, graph, now_ms);
                        let ent_b = compute_epistemic_entrenchment(fb, graph, now_ms);
                        let subj_name = graph
                            .get_entity(subj_id)
                            .map(|e| e.canonical_name.as_str())
                            .unwrap_or(subj_id.as_str());
                        detected.push(GraphContradiction {
                            contradiction_id: format!("clash_{}", Uuid::now_v7().simple()),
                            kind,
                            subject_id: subj_id.clone(),
                            fact_a: fa.id.clone(),
                            fact_b: fb.id.clone(),
                            entrenchment_a: ent_a,
                            entrenchment_b: ent_b,
                            description: format!(
                                "Conflict on '{}': [{} ({})] vs [{} ({})]",
                                subj_name,
                                fa.predicate,
                                fa.polarity.as_str(),
                                fb.predicate,
                                fb.polarity.as_str()
                            ),
                        });
                    }
                }
            }
        }
        detected
    }

    /// Scans pinned Core Memory blocks for duplicate `Key: Value` lines carrying contradictory values
    /// (e.g., `Timezone: PST` followed later by `Timezone: UTC` after an append without replace).
    pub fn detect_core_block_contradictions(
        &self,
        core_bank: &CoreMemoryBank,
    ) -> Vec<CoreBlockContradiction> {
        let mut clashes = Vec::new();
        for block in core_bank.list_blocks_ordered() {
            if block.read_only {
                continue;
            }
            let mut seen_slots: BTreeMap<String, (String, String)> = BTreeMap::new();
            for raw_line in block.value.lines() {
                let line = raw_line.trim();
                if line.is_empty() || line.starts_with('#') || line.starts_with('[') {
                    continue;
                }
                if let Some((k_raw, v_raw)) = line.split_once(':') {
                    let key_norm = k_raw
                        .trim()
                        .trim_start_matches('-')
                        .trim()
                        .to_lowercase();
                    let val_clean = v_raw.trim().to_owned();
                    if key_norm.is_empty()
                        || key_norm.len() > 36
                        || key_norm.contains("//")
                        || val_clean.is_empty()
                    {
                        continue;
                    }
                    if let Some((older_line, older_val)) = seen_slots.get(&key_norm)
                        && !older_val.eq_ignore_ascii_case(&val_clean)
                    {
                        clashes.push(CoreBlockContradiction {
                            block_label: block.id.0.clone(),
                            slot_key: key_norm.clone(),
                            older_line: older_line.clone(),
                            newer_line: raw_line.to_owned(),
                        });
                    }
                    seen_slots.insert(key_norm, (raw_line.to_owned(), val_clean));
                }
            }
        }
        clashes
    }

    /// Detects and resolves contradictions across both `graph` and `core_bank` according to `self.policy`.
    pub fn resolve_all(
        &mut self,
        graph: &mut BiTemporalKnowledgeGraph,
        core_bank: &mut CoreMemoryBank,
        edit_journal: Option<&mut CoreEditJournal>,
        now_ms: Option<i64>,
    ) -> Result<BeliefRevisionReport, CognitiveMemoryError> {
        let ts_now = now_ms.unwrap_or_else(current_epoch_ms);
        let graph_clashes = self.detect_graph_contradictions(graph, ts_now);
        let core_clashes = self.detect_core_block_contradictions(core_bank);

        let mut report = BeliefRevisionReport {
            detected_graph_contradictions: graph_clashes.clone(),
            detected_core_contradictions: core_clashes.clone(),
            ..BeliefRevisionReport::default()
        };

        if self.policy == BeliefRevisionPolicy::AuditReportOnly {
            return Ok(report);
        }

        let mut already_invalidated = BTreeSet::new();

        for clash in graph_clashes {
            if already_invalidated.contains(&clash.fact_a)
                || already_invalidated.contains(&clash.fact_b)
            {
                continue;
            }
            let (Some(fa), Some(fb)) = (graph.get_fact(&clash.fact_a), graph.get_fact(&clash.fact_b))
            else {
                continue;
            };

            let a_wins = match self.policy {
                BeliefRevisionPolicy::StrictTemporalRecency => {
                    (fa.temporal.valid_from_ms, fa.temporal.recorded_at_ms)
                        >= (fb.temporal.valid_from_ms, fb.temporal.recorded_at_ms)
                }
                BeliefRevisionPolicy::EpistemicEntrenchmentWeighted => {
                    if (clash.entrenchment_a - clash.entrenchment_b).abs() > 1e-6 {
                        clash.entrenchment_a > clash.entrenchment_b
                    } else {
                        fa.temporal.recorded_at_ms >= fb.temporal.recorded_at_ms
                    }
                }
                BeliefRevisionPolicy::AuditReportOnly => true,
            };

            let (winner_id, loser_id, win_e, lose_e, winner_valid_from) = if a_wins {
                (
                    clash.fact_a.clone(),
                    clash.fact_b.clone(),
                    clash.entrenchment_a,
                    clash.entrenchment_b,
                    fa.temporal.valid_from_ms,
                )
            } else {
                (
                    clash.fact_b.clone(),
                    clash.fact_a.clone(),
                    clash.entrenchment_b,
                    clash.entrenchment_a,
                    fb.temporal.valid_from_ms,
                )
            };

            graph.invalidate_fact(&loser_id, winner_valid_from.max(ts_now), Some(ts_now))?;
            already_invalidated.insert(loser_id.clone());
            report.invalidated_fact_ids.push(loser_id.clone());

            let rec = BeliefRevisionAuditRecord {
                revision_id: format!("brev_{}", Uuid::now_v7().simple()),
                kind: clash.kind,
                surviving_id: winner_id.0,
                retracted_id: loser_id.0,
                surviving_entrenchment: win_e,
                retracted_entrenchment: lose_e,
                rationale: format!(
                    "AGM contraction under {:?}: {} (E={:.3} > {:.3})",
                    self.policy, clash.description, win_e, lose_e
                ),
                resolved_at_ms: ts_now,
            };
            self.audit_history.push(rec.clone());
            report.audit_records.push(rec);
        }

        // Deduplicate stale conflicting `Key: Value` lines in Core Memory blocks by retaining the newer value
        let mut journal_opt = edit_journal;
        let mut touched_blocks = BTreeSet::new();
        for c_clash in core_clashes {
            let Ok(block) = core_bank.get_block(&c_clash.block_label) else {
                continue;
            };
            // Remove the first exact occurrence of `older_line` while preserving `newer_line`
            let filtered_lines: Vec<&str> = {
                let mut removed_once = false;
                block
                    .value
                    .lines()
                    .filter(|&ln| {
                        if !removed_once && ln == c_clash.older_line {
                            removed_once = true;
                            false
                        } else {
                            true
                        }
                    })
                    .collect()
            };
            let synthesized = filtered_lines.join("\n");
            if synthesized != block.value {
                let rationale = format!(
                    "Belief revision resolved duplicate slot '{}' in block '{}'",
                    c_clash.slot_key, c_clash.block_label
                );
                core_bank.core_memory_rethink(
                    &c_clash.block_label,
                    &synthesized,
                    &rationale,
                    None,
                    journal_opt.as_deref_mut(),
                )?;
                touched_blocks.insert(c_clash.block_label.clone());

                let rec = BeliefRevisionAuditRecord {
                    revision_id: format!("brev_{}", Uuid::now_v7().simple()),
                    kind: ContradictionKind::CoreBlockSlotClash {
                        block_label: c_clash.block_label,
                        slot_key: c_clash.slot_key,
                    },
                    surviving_id: c_clash.newer_line,
                    retracted_id: c_clash.older_line,
                    surviving_entrenchment: 1.0,
                    retracted_entrenchment: 0.5,
                    rationale,
                    resolved_at_ms: ts_now,
                };
                self.audit_history.push(rec.clone());
                report.audit_records.push(rec);
            }
        }
        report.repaired_core_blocks = touched_blocks.into_iter().collect();

        Ok(report)
    }

    fn are_predicates_exclusive(&self, a: &str, b: &str) -> bool {
        self.exclusive_predicates
            .get(a)
            .is_some_and(|set| set.contains(b))
    }
}

fn intervals_overlap(a: &FactAssertion, b: &FactAssertion) -> bool {
    let start = a.temporal.valid_from_ms.max(b.temporal.valid_from_ms);
    let end = match (a.temporal.valid_until_ms, b.temporal.valid_until_ms) {
        (Some(ua), Some(ub)) => Some(ua.min(ub)),
        (Some(ua), None) => Some(ua),
        (None, Some(ub)) => Some(ub),
        (None, None) => None,
    };
    end.is_none_or(|e| start < e)
}

/// Computes AGM epistemic entrenchment `E(f)` combining source authority, confidence,
/// corroborating episode count, and smooth recency tie-breaking.
fn compute_epistemic_entrenchment(
    fact: &FactAssertion,
    graph: &BiTemporalKnowledgeGraph,
    now_ms: i64,
) -> f64 {
    let mut best_authority = 0.60_f64;
    for ep_id in &fact.provenance_episodes {
        if let Some(ep) = graph.get_episode(ep_id) {
            let auth = match ep.source_kind {
                EpisodeSourceKind::UserExplicitCorrection => 1.00,
                EpisodeSourceKind::ConversationTurn => 0.78,
                EpisodeSourceKind::DocumentSection => 0.74,
                EpisodeSourceKind::ToolObservation => 0.82,
                EpisodeSourceKind::SleepReflection => 0.62,
            };
            if auth > best_authority {
                best_authority = auth;
            }
        }
    }

    let evidence_bonus = ((fact.provenance_episodes.len() as f64).ln_1p() * 0.12).min(0.24);
    let age_days = ((now_ms - fact.temporal.valid_from_ms).max(0) as f64) / 86_400_000.0;
    let recency = 1.0 / (1.0 + 0.03 * age_days);

    0.38 * best_authority + 0.34 * fact.confidence + 0.16 * recency + 0.12 * (0.5 + evidence_bonus)
}
