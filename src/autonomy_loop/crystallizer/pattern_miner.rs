use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::autonomy_loop::crystallizer::trajectory::{
    NormalizedTrajectory, StepDataFlowEdge, TrajectoryStep,
};

/// Concrete occurrence of a mined workflow motif inside a specific `NormalizedTrajectory`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MotifInstance {
    pub episode_id: String,
    pub goal_category: String,
    pub matched_indices: Vec<usize>,
    pub steps: Vec<TrajectoryStep>,
    pub internal_dataflow: Vec<StepDataFlowEdge>,
}

/// Recurring multi-step workflow pattern discovered across verified trajectories.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MinedWorkflowMotif {
    pub motif_id: String,
    pub pattern_hash: String,
    pub token_sequence: Vec<String>,
    pub episode_support: usize,
    pub step_length: usize,
    pub dataflow_cohesion: f64,
    pub mdl_compression_gain: f64,
    pub avg_duration_ms: f64,
    pub dominant_goal_category: String,
    pub instances: Vec<MotifInstance>,
}

/// Configuration bounds for PrefixSpan-inspired workflow sequence mining.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MinerConfig {
    pub min_episode_support: usize,
    pub min_motif_length: usize,
    pub max_motif_length: usize,
    /// Maximum allowed non-matching intervening noise steps between consecutive motif tokens (`0` = strictly contiguous).
    pub max_inter_step_gap: usize,
    pub filter_subsumed_subpatterns: bool,
    pub min_mdl_gain: f64,
}

impl Default for MinerConfig {
    fn default() -> Self {
        Self {
            min_episode_support: 2,
            min_motif_length: 2,
            max_motif_length: 8,
            max_inter_step_gap: 1,
            filter_subsumed_subpatterns: true,
            min_mdl_gain: 1.0,
        }
    }
}

/// Prefix-projected projection pointer `(trajectory_idx, matched_step_positions)` used during PrefixSpan growth.
#[derive(Debug, Clone)]
struct ProjectedOccurrence {
    traj_idx: usize,
    positions: Vec<usize>,
}

/// PrefixSpan-style frequent bounded-gap workflow pattern miner with MDL compression ranking
/// and closed-pattern subsumption pruning.
#[derive(Debug, Clone)]
pub struct TrajectoryPatternMiner {
    pub config: MinerConfig,
}

impl Default for TrajectoryPatternMiner {
    fn default() -> Self {
        Self::new(MinerConfig::default())
    }
}

impl TrajectoryPatternMiner {
    pub fn new(config: MinerConfig) -> Self {
        Self { config }
    }

    /// Mines recurring multi-step workflow motifs from `trajectories`, removes redundant sub-motifs,
    /// and ranks candidates descending by MDL compression & dataflow cohesion utility.
    pub fn mine_motifs(&self, trajectories: &[NormalizedTrajectory]) -> Vec<MinedWorkflowMotif> {
        if trajectories.len() < self.config.min_episode_support {
            return Vec::new();
        }

        // Seed 1-length prefix projections across all trajectories.
        let mut seed_map: BTreeMap<String, Vec<ProjectedOccurrence>> = BTreeMap::new();
        for (t_idx, traj) in trajectories.iter().enumerate() {
            for (pos, tok) in traj.structural_tokens.iter().enumerate() {
                seed_map
                    .entry(tok.clone())
                    .or_default()
                    .push(ProjectedOccurrence {
                        traj_idx: t_idx,
                        positions: vec![pos],
                    });
            }
        }

        let mut raw_discovered: Vec<(Vec<String>, Vec<ProjectedOccurrence>)> = Vec::new();
        for (tok, occs) in seed_map {
            if Self::distinct_episode_support(&occs) >= self.config.min_episode_support {
                self.grow_prefix(
                    trajectories,
                    vec![tok],
                    occs,
                    &mut raw_discovered,
                );
            }
        }

        // Materialize MinedWorkflowMotif records for patterns satisfying length and MDL gain thresholds.
        let mut motifs = Vec::new();
        for (idx, (seq, occs)) in raw_discovered.into_iter().enumerate() {
            if seq.len() < self.config.min_motif_length {
                continue;
            }
            if let Some(motif) = self.build_motif_record(idx + 1, seq, &occs, trajectories)
                && motif.mdl_compression_gain >= self.config.min_mdl_gain
            {
                motifs.push(motif);
            }
        }

        if self.config.filter_subsumed_subpatterns {
            motifs = Self::prune_subsumed_subpatterns(motifs);
        }

        motifs.sort_by(|a, b| {
            let score_a = a.mdl_compression_gain * (1.0 + 0.4 * a.dataflow_cohesion);
            let score_b = b.mdl_compression_gain * (1.0 + 0.4 * b.dataflow_cohesion);
            score_b
                .partial_cmp(&score_a)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.step_length.cmp(&a.step_length))
                .then_with(|| a.pattern_hash.cmp(&b.pattern_hash))
        });

        for (rank, m) in motifs.iter_mut().enumerate() {
            m.motif_id = format!("motif_{:03}", rank + 1);
        }
        motifs
    }

    fn grow_prefix(
        &self,
        trajectories: &[NormalizedTrajectory],
        prefix: Vec<String>,
        occurrences: Vec<ProjectedOccurrence>,
        out: &mut Vec<(Vec<String>, Vec<ProjectedOccurrence>)>,
    ) {
        if prefix.len() >= self.config.min_motif_length {
            out.push((prefix.clone(), occurrences.clone()));
        }
        if prefix.len() >= self.config.max_motif_length {
            return;
        }

        // Scan bounded-gap suffix window after each occurrence's last matched position.
        let mut extensions: BTreeMap<String, Vec<ProjectedOccurrence>> = BTreeMap::new();
        let max_offset = self.config.max_inter_step_gap + 1;

        for occ in &occurrences {
            let traj = &trajectories[occ.traj_idx];
            let last_pos = *occ.positions.last().expect("non-empty prefix");
            let upper = (last_pos + 1 + max_offset).min(traj.structural_tokens.len());

            // Avoid adding duplicate identical-end-position projections within the same window per occurrence.
            for next_pos in (last_pos + 1)..upper {
                let next_tok = &traj.structural_tokens[next_pos];
                let mut extended_positions = occ.positions.clone();
                extended_positions.push(next_pos);
                extensions
                    .entry(next_tok.clone())
                    .or_default()
                    .push(ProjectedOccurrence {
                        traj_idx: occ.traj_idx,
                        positions: extended_positions,
                    });
            }
        }

        for (ext_tok, ext_occs) in extensions {
            if Self::distinct_episode_support(&ext_occs) >= self.config.min_episode_support {
                let mut next_prefix = prefix.clone();
                next_prefix.push(ext_tok);
                self.grow_prefix(trajectories, next_prefix, ext_occs, out);
            }
        }
    }

    fn distinct_episode_support(occs: &[ProjectedOccurrence]) -> usize {
        let mut seen = BTreeSet::new();
        for o in occs {
            seen.insert(o.traj_idx);
        }
        seen.len()
    }

    fn build_motif_record(
        &self,
        seq_num: usize,
        token_sequence: Vec<String>,
        occs: &[ProjectedOccurrence],
        trajectories: &[NormalizedTrajectory],
    ) -> Option<MinedWorkflowMotif> {
        // Keep one canonical (earliest-starting) occurrence per distinct episode for clean support & parameterization.
        let mut first_per_traj: BTreeMap<usize, &ProjectedOccurrence> = BTreeMap::new();
        for occ in occs {
            first_per_traj.entry(occ.traj_idx).or_insert(occ);
        }
        let support = first_per_traj.len();
        if support < self.config.min_episode_support {
            return None;
        }

        let step_len = token_sequence.len();
        let mut instances = Vec::with_capacity(support);
        let mut cat_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut total_dur_ms = 0u64;
        let mut internal_edge_sum = 0usize;

        for (&t_idx, occ) in &first_per_traj {
            let traj = &trajectories[t_idx];
            *cat_counts.entry(traj.goal_category.clone()).or_insert(0) += 1;

            let mut pos_to_local: BTreeMap<usize, usize> = BTreeMap::new();
            let mut steps = Vec::with_capacity(step_len);
            for (local_i, &orig_pos) in occ.positions.iter().enumerate() {
                pos_to_local.insert(orig_pos, local_i);
                let step = traj.spine_steps[orig_pos].clone();
                total_dur_ms += step.duration_ms;
                steps.push(step);
            }

            let mut internal_dataflow = Vec::new();
            for edge in &traj.dataflow_edges {
                if let (Some(&lp), Some(&lc)) = (
                    pos_to_local.get(&edge.producer_pos),
                    pos_to_local.get(&edge.consumer_pos),
                ) && lp < lc
                {
                    internal_dataflow.push(StepDataFlowEdge {
                        producer_pos: lp,
                        producer_output_key: edge.producer_output_key.clone(),
                        consumer_pos: lc,
                        consumer_arg_key: edge.consumer_arg_key.clone(),
                    });
                }
            }
            internal_edge_sum += internal_dataflow.len();

            instances.push(MotifInstance {
                episode_id: traj.episode_id.clone(),
                goal_category: traj.goal_category.clone(),
                matched_indices: occ.positions.clone(),
                steps,
                internal_dataflow,
            });
        }

        let max_possible_chain_edges = (step_len.saturating_sub(1) * support).max(1);
        let dataflow_cohesion =
            ((internal_edge_sum as f64) / (max_possible_chain_edges as f64)).clamp(0.0, 1.0);

        // MDL compression gain: steps saved across `support` invocations minus description overhead `step_len`.
        let steps_saved = ((step_len.saturating_sub(1)) * support) as f64;
        let description_cost = (step_len as f64) * 0.5;
        let mdl_compression_gain = steps_saved - description_cost;

        let dominant_goal_category = cat_counts
            .into_iter()
            .max_by_key(|(_, c)| *c)
            .map_or_else(|| "general".to_string(), |(k, _)| k);

        let mut hasher = Sha256::new();
        for t in &token_sequence {
            hasher.update(t.as_bytes());
            hasher.update(b"|");
        }
        let digest = hasher.finalize();
        let mut pattern_hash = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut pattern_hash, "{b:02x}");
        }

        Some(MinedWorkflowMotif {
            motif_id: format!("motif_raw_{seq_num}"),
            pattern_hash,
            token_sequence,
            episode_support: support,
            step_length: step_len,
            dataflow_cohesion,
            mdl_compression_gain,
            avg_duration_ms: (total_dur_ms as f64) / (support as f64),
            dominant_goal_category,
            instances,
        })
    }

    /// Eliminates closed-pattern duplicates where shorter pattern `A` is an ordered subsequence
    /// of longer pattern `B` AND `B.episode_support >= A.episode_support`.
    fn prune_subsumed_subpatterns(motifs: Vec<MinedWorkflowMotif>) -> Vec<MinedWorkflowMotif> {
        let mut kept = Vec::new();
        for cand in &motifs {
            let subsumed = motifs.iter().any(|other| {
                other.step_length > cand.step_length
                    && other.episode_support >= cand.episode_support
                    && is_ordered_subsequence(&cand.token_sequence, &other.token_sequence)
            });
            if !subsumed {
                kept.push(cand.clone());
            }
        }
        kept
    }
}

fn is_ordered_subsequence(needle: &[String], haystack: &[String]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    let mut n_idx = 0usize;
    for item in haystack {
        if item == &needle[n_idx] {
            n_idx += 1;
            if n_idx == needle.len() {
                return true;
            }
        }
    }
    false
}
