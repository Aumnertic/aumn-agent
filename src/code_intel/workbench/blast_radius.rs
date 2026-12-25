use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::code_intel::dep_graph::RepoGraph;
use crate::code_intel::types::{RefKind, SymbolId, SymbolKind};
use crate::code_intel::workbench::semantic_diff::SemanticDiffReport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImpactSeverity {
    Low,
    Moderate,
    High,
    Critical,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImpactedSymbol {
    pub symbol_id: SymbolId,
    pub qualified_name: String,
    pub kind: SymbolKind,
    pub file_path: String,
    pub hop_distance: usize,
    pub impact_score: f64,
    pub via_edge_kind: RefKind,
    pub propagation_chain: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BlastRadiusReport {
    pub seed_symbols: Vec<SymbolId>,
    pub directly_impacted: Vec<ImpactedSymbol>,
    pub transitively_impacted: Vec<ImpactedSymbol>,
    pub affected_files: Vec<String>,
    pub risk_score: f64,
    pub severity: ImpactSeverity,
}

/// Computes transitive caller/subtype/type-reference blast radius across [`RepoGraph`].
#[derive(Debug, Clone)]
pub struct BlastRadiusAnalyzer {
    pub max_hops: usize,
    pub min_score_cutoff: f64,
}

impl Default for BlastRadiusAnalyzer {
    fn default() -> Self {
        Self {
            max_hops: 4,
            min_score_cutoff: 0.08,
        }
    }
}

impl BlastRadiusAnalyzer {
    /// Resolves modified 1-indexed `(start_line, end_line)` spans per file into seed symbols
    /// and computes their transitive impact footprint.
    pub fn analyze_edited_ranges(
        &self,
        graph: &RepoGraph,
        edited_ranges: &HashMap<String, Vec<(usize, usize)>>,
    ) -> BlastRadiusReport {
        let mut seeds: Vec<(SymbolId, f64)> = Vec::new();
        let mut seen_seeds = HashSet::new();

        for (file_path, ranges) in edited_ranges {
            for sym in graph.symbols_in_file(file_path) {
                let touched = ranges.iter().any(|&(s, e)| {
                    sym.span.start.line <= e.max(s) && s <= sym.span.end.line
                });
                if touched && seen_seeds.insert(sym.id) {
                    let seed_weight = if sym.visibility.is_exported() {
                        1.25
                    } else {
                        1.0
                    };
                    seeds.push((sym.id, seed_weight));
                }
            }
        }

        self.propagate_from_weighted_seeds(graph, &seeds)
    }

    /// Computes blast radius directly from a [`SemanticDiffReport`], amplifying breaking API mutations.
    pub fn analyze_semantic_diff(
        &self,
        graph: &RepoGraph,
        diff_report: &SemanticDiffReport,
    ) -> BlastRadiusReport {
        let mut seeds: Vec<(SymbolId, f64)> = Vec::new();
        let mut seen = HashSet::new();

        for delta in &diff_report.symbol_deltas {
            for def in graph.symbols_in_file(&delta.file_path) {
                if def.qualified_name == delta.qualified_name
                    && def.kind == delta.kind
                    && seen.insert(def.id)
                {
                    let weight = if delta.is_breaking_public_api {
                        1.75
                    } else if def.visibility.is_exported() {
                        1.20
                    } else {
                        0.95
                    };
                    seeds.push((def.id, weight));
                }
            }
        }

        self.propagate_from_weighted_seeds(graph, &seeds)
    }

    pub fn propagate_from_weighted_seeds(
        &self,
        graph: &RepoGraph,
        seeds: &[(SymbolId, f64)],
    ) -> BlastRadiusReport {
        let seed_ids: Vec<SymbolId> = seeds.iter().map(|(id, _)| *id).collect();
        let seed_set: HashSet<SymbolId> = seed_ids.iter().copied().collect();

        let mut best_hop: HashMap<SymbolId, usize> = HashMap::new();
        let mut best_score: HashMap<SymbolId, f64> = HashMap::new();
        let mut best_meta: HashMap<SymbolId, (RefKind, Vec<String>)> = HashMap::new();
        let mut affected_files: BTreeSet<String> = BTreeSet::new();

        let mut queue: VecDeque<(SymbolId, usize, f64, Vec<String>)> = VecDeque::new();
        for &(id, weight) in seeds {
            if let Some(def) = graph.symbol(id) {
                affected_files.insert(def.file_path.clone());
                best_hop.insert(id, 0);
                best_score.insert(id, weight);
                queue.push_back((id, 0, weight, vec![def.qualified_name.clone()]));
            }
        }

        while let Some((curr_id, hop, curr_score, chain)) = queue.pop_front() {
            if hop >= self.max_hops {
                continue;
            }
            let next_hop = hop + 1;

            for edge in graph.incoming_edges(curr_id) {
                affected_files.insert(edge.from_file.clone());
                let attenuation = edge_propagation_factor(edge.kind);
                let next_score = curr_score * attenuation;
                if next_score < self.min_score_cutoff {
                    continue;
                }

                let dependent_candidates: Vec<SymbolId> = if let Some(caller_id) = edge.from_symbol {
                    vec![caller_id]
                } else {
                    graph
                        .symbols_in_file(&edge.from_file)
                        .into_iter()
                        .filter(|d| d.parent_id.is_none())
                        .map(|d| d.id)
                        .collect()
                };

                for dep_id in dependent_candidates {
                    if seed_set.contains(&dep_id) {
                        continue;
                    }
                    let Some(dep_def) = graph.symbol(dep_id) else {
                        continue;
                    };
                    let should_relax = match best_score.get(&dep_id) {
                        None => true,
                        Some(&existing) => next_score > existing + 1e-6,
                    };
                    if should_relax {
                        let min_h = best_hop
                            .get(&dep_id)
                            .copied()
                            .map_or(next_hop, |h| h.min(next_hop));
                        best_hop.insert(dep_id, min_h);
                        best_score.insert(dep_id, next_score);
                        let mut next_chain = chain.clone();
                        next_chain.push(dep_def.qualified_name.clone());
                        best_meta.insert(dep_id, (edge.kind, next_chain.clone()));
                        queue.push_back((dep_id, min_h, next_score, next_chain));
                    }
                }
            }
        }

        let mut directly_impacted = Vec::new();
        let mut transitively_impacted = Vec::new();

        for (&sym_id, &score) in &best_score {
            if seed_set.contains(&sym_id) {
                continue;
            }
            let Some(def) = graph.symbol(sym_id) else {
                continue;
            };
            let hop = best_hop.get(&sym_id).copied().unwrap_or(1);
            let (via_kind, chain) = best_meta
                .remove(&sym_id)
                .unwrap_or((RefKind::Call, vec![def.qualified_name.clone()]));
            let item = ImpactedSymbol {
                symbol_id: sym_id,
                qualified_name: def.qualified_name.clone(),
                kind: def.kind,
                file_path: def.file_path.clone(),
                hop_distance: hop,
                impact_score: score,
                via_edge_kind: via_kind,
                propagation_chain: chain,
            };
            if hop == 1 {
                directly_impacted.push(item);
            } else {
                transitively_impacted.push(item);
            }
        }

        let cmp_impact = |a: &ImpactedSymbol, b: &ImpactedSymbol| {
            b.impact_score
                .partial_cmp(&a.impact_score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.qualified_name.cmp(&b.qualified_name))
        };
        directly_impacted.sort_by(cmp_impact);
        transitively_impacted.sort_by(cmp_impact);

        let raw_risk: f64 = seeds.iter().map(|(_, w)| *w * 0.5).sum::<f64>()
            + directly_impacted.iter().map(|x| x.impact_score).sum::<f64>()
            + transitively_impacted
                .iter()
                .map(|x| x.impact_score * 0.7)
                .sum::<f64>()
            + (affected_files.len().saturating_sub(1) as f64) * 0.4;

        let severity = if raw_risk >= 12.0 || affected_files.len() >= 10 {
            ImpactSeverity::Critical
        } else if raw_risk >= 5.5 || affected_files.len() >= 5 {
            ImpactSeverity::High
        } else if raw_risk >= 2.0 || affected_files.len() >= 2 {
            ImpactSeverity::Moderate
        } else {
            ImpactSeverity::Low
        };

        BlastRadiusReport {
            seed_symbols: seed_ids,
            directly_impacted,
            transitively_impacted,
            affected_files: affected_files.into_iter().collect(),
            risk_score: raw_risk,
            severity,
        }
    }
}

fn edge_propagation_factor(kind: RefKind) -> f64 {
    match kind {
        RefKind::Inherit | RefKind::Implement => 0.85,
        RefKind::TypeRef | RefKind::TableRef => 0.75,
        RefKind::Call | RefKind::MacroInvoke => 0.65,
        RefKind::Import => 0.55,
        RefKind::FieldAccess => 0.50,
        RefKind::DocLink => 0.25,
    }
}
