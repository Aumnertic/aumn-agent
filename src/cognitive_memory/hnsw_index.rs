//! Pure-Rust Hierarchical Navigable Small World (HNSW) & Scalar-Quantized INT8 Vector Index
//! with Malkov-Yashunin Heuristic Neighbor Diversity, Deterministic SplitMix64 Level Sampling,
//! Soft-Delete Tombstones, and Compact Binary SQLite `BLOB` Persistence.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, BinaryHeap};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::quantization::{QuantizedVectorInt8, VectorMetric};
use super::types::CognitiveMemoryError;

const HNSW_BLOB_MAGIC: [u8; 4] = *b"HNSW";
const HNSW_BLOB_VERSION: u8 = 1;

/// Configuration parameters for `HnswQuantizedIndex`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HnswConfig {
    pub dimension: usize,
    /// Target bidirectional degree per layer `l >= 1` (typically `12..32`).
    pub m: usize,
    /// Maximum degree at base layer `l = 0` (typically `2 * m`).
    pub m_max0: usize,
    /// Dynamic candidate list width during graph insertion (`ef_construction`).
    pub ef_construction: usize,
    /// Default dynamic candidate list width during k-NN queries (`ef_search`).
    pub ef_search: usize,
    /// Level generation normalization multiplier `1 / ln(M)`.
    pub level_lambda: f64,
    pub metric: VectorMetric,
    pub deterministic_seed: u64,
}

impl HnswConfig {
    pub fn new(dimension: usize, metric: VectorMetric) -> Self {
        let m = 16usize;
        Self {
            dimension: dimension.max(1),
            m,
            m_max0: m * 2,
            ef_construction: 64,
            ef_search: 48,
            level_lambda: 1.0 / (m as f64).ln(),
            metric,
            deterministic_seed: 0x9E37_79B9_7F4A_7C15,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct HnswNode {
    doc_id: String,
    level: usize,
    deleted: bool,
    quantized: QuantizedVectorInt8,
    neighbors_by_layer: Vec<Vec<u32>>,
}

/// Nearest-neighbor hit returned by `HnswQuantizedIndex::search`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VectorSearchHit {
    pub doc_id: String,
    pub distance: f32,
    pub similarity: f64,
}

#[derive(Debug, Clone, Copy)]
struct MinDistCandidate {
    node_id: u32,
    distance: f32,
}

impl PartialEq for MinDistCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.node_id == other.node_id && self.distance.to_bits() == other.distance.to_bits()
    }
}
impl Eq for MinDistCandidate {}

impl PartialOrd for MinDistCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MinDistCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Reversed so Rust's max-BinaryHeap pops the SMALLEST distance first
        other
            .distance
            .total_cmp(&self.distance)
            .then_with(|| other.node_id.cmp(&self.node_id))
    }
}

#[derive(Debug, Clone, Copy)]
struct MaxDistCandidate {
    node_id: u32,
    distance: f32,
}

impl PartialEq for MaxDistCandidate {
    fn eq(&self, other: &Self) -> bool {
        self.node_id == other.node_id && self.distance.to_bits() == other.distance.to_bits()
    }
}
impl Eq for MaxDistCandidate {}

impl PartialOrd for MaxDistCandidate {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for MaxDistCandidate {
    fn cmp(&self, other: &Self) -> Ordering {
        // Normal order so BinaryHeap pops the WORST (largest distance) candidate first
        self.distance
            .total_cmp(&other.distance)
            .then_with(|| self.node_id.cmp(&other.node_id))
    }
}

/// Pure-Rust multi-layer HNSW graph storing INT8 scalar-quantized vectors with binary SQLite `BLOB` persistence.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HnswQuantizedIndex {
    config: HnswConfig,
    nodes: Vec<HnswNode>,
    doc_to_node: BTreeMap<String, u32>,
    entry_point: Option<u32>,
    max_level: usize,
    active_count: usize,
    prng_state: u64,
}

impl HnswQuantizedIndex {
    pub fn new(config: HnswConfig) -> Self {
        let seed = if config.deterministic_seed == 0 {
            0xD1B5_4A32_D192_ED03
        } else {
            config.deterministic_seed
        };
        Self {
            config,
            nodes: Vec::new(),
            doc_to_node: BTreeMap::new(),
            entry_point: None,
            max_level: 0,
            active_count: 0,
            prng_state: seed,
        }
    }

    pub fn config(&self) -> &HnswConfig {
        &self.config
    }

    pub fn dimension(&self) -> usize {
        self.config.dimension
    }

    pub fn len(&self) -> usize {
        self.active_count
    }

    pub fn is_empty(&self) -> bool {
        self.active_count == 0
    }

    pub fn max_level(&self) -> usize {
        self.max_level
    }

    /// Retrieves the quantized INT8 vector for `doc_id` if active.
    pub fn quantized_vector_for(&self, doc_id: &str) -> Option<&QuantizedVectorInt8> {
        let &nid = self.doc_to_node.get(doc_id)?;
        let node = self.nodes.get(nid as usize)?;
        if node.deleted {
            None
        } else {
            Some(&node.quantized)
        }
    }

    /// Soft-deletes `doc_id` via tombstone marking so graph connectivity remains intact.
    pub fn remove(&mut self, doc_id: &str) -> bool {
        let Some(nid) = self.doc_to_node.remove(doc_id) else {
            return false;
        };
        if let Some(node) = self.nodes.get_mut(nid as usize)
            && !node.deleted
        {
            node.deleted = true;
            self.active_count = self.active_count.saturating_sub(1);
            return true;
        }
        false
    }

    /// Inserts or replaces `doc_id` with `vector` into the multi-layer HNSW graph.
    pub fn upsert(&mut self, doc_id: impl Into<String>, vector: &[f32]) -> Result<(), CognitiveMemoryError> {
        if vector.len() != self.config.dimension {
            return Err(CognitiveMemoryError::Validation(format!(
                "vector dimension mismatch: expected {}, got {}",
                self.config.dimension,
                vector.len()
            )));
        }
        let doc_id_str = doc_id.into();
        if self.doc_to_node.contains_key(&doc_id_str) {
            self.remove(&doc_id_str);
        }

        let quantized = QuantizedVectorInt8::quantize(vector)?;
        let level = self.sample_random_level();
        let new_id = self.nodes.len() as u32;

        let node = HnswNode {
            doc_id: doc_id_str.clone(),
            level,
            deleted: false,
            quantized: quantized.clone(),
            neighbors_by_layer: vec![Vec::new(); level + 1],
        };
        self.nodes.push(node);
        self.doc_to_node.insert(doc_id_str, new_id);
        self.active_count += 1;

        let Some(mut curr_ep) = self.entry_point else {
            self.entry_point = Some(new_id);
            self.max_level = level;
            return Ok(());
        };

        let current_max_l = self.max_level;
        let mut curr_dist = self.symmetric_node_dist(new_id, curr_ep);

        // Phase 1: Greedy 1-NN descent from top layer down to `level + 1`
        if current_max_l > level {
            for lc in ((level + 1)..=current_max_l).rev() {
                let mut changed = true;
                while changed {
                    changed = false;
                    let neighbors = self.layer_neighbors_cloned(curr_ep, lc);
                    for nb in neighbors {
                        let d = self.symmetric_node_dist(new_id, nb);
                        if d < curr_dist {
                            curr_dist = d;
                            curr_ep = nb;
                            changed = true;
                        }
                    }
                }
            }
        }

        // Phase 2: Beam search & heuristic neighbor connection from `min(level, current_max_l)` down to `0`
        let top_connect_layer = level.min(current_max_l);
        let mut entry_candidates = vec![curr_ep];

        for lc in (0..=top_connect_layer).rev() {
            let max_deg = if lc == 0 {
                self.config.m_max0
            } else {
                self.config.m
            };
            let found = self.search_layer_quantized(
                &quantized,
                &entry_candidates,
                self.config.ef_construction.max(max_deg),
                lc,
            );
            let chosen = self.select_neighbors_heuristic(&quantized, &found, self.config.m);

            self.nodes[new_id as usize].neighbors_by_layer[lc] =
                chosen.iter().map(|c| c.node_id).collect();

            for cand in &chosen {
                let nb_id = cand.node_id;
                if nb_id == new_id {
                    continue;
                }
                let need_prune = {
                    let nb_neighbors = &mut self.nodes[nb_id as usize].neighbors_by_layer[lc];
                    if !nb_neighbors.contains(&new_id) {
                        nb_neighbors.push(new_id);
                    }
                    nb_neighbors.len() > max_deg
                };
                if need_prune {
                    let nb_quant = self.nodes[nb_id as usize].quantized.clone();
                    let current_list: Vec<MinDistCandidate> = self.nodes[nb_id as usize]
                        .neighbors_by_layer[lc]
                        .iter()
                        .map(|&other_id| MinDistCandidate {
                            node_id: other_id,
                            distance: nb_quant.symmetric_distance(
                                &self.nodes[other_id as usize].quantized,
                                self.config.metric,
                            ),
                        })
                        .collect();
                    let pruned = self.select_neighbors_heuristic(&nb_quant, &current_list, max_deg);
                    self.nodes[nb_id as usize].neighbors_by_layer[lc] =
                        pruned.into_iter().map(|c| c.node_id).collect();
                }
            }

            if !found.is_empty() {
                entry_candidates = found.into_iter().map(|c| c.node_id).collect();
            }
        }

        if level > self.max_level {
            self.max_level = level;
            self.entry_point = Some(new_id);
        }
        Ok(())
    }

    /// Queries the HNSW index for the `top_k` closest active vectors using asymmetric `f32`-to-`INT8` distances.
    pub fn search(
        &self,
        query: &[f32],
        top_k: usize,
        ef_override: Option<usize>,
        allowed_doc_ids: Option<&BTreeSet<String>>,
    ) -> Result<Vec<VectorSearchHit>, CognitiveMemoryError> {
        if query.len() != self.config.dimension {
            return Err(CognitiveMemoryError::Validation(format!(
                "query vector dimension mismatch: expected {}, got {}",
                self.config.dimension,
                query.len()
            )));
        }
        if self.active_count == 0 || top_k == 0 {
            return Ok(Vec::new());
        }
        let Some(mut curr_ep) = self.entry_point else {
            return Ok(Vec::new());
        };

        let query_norm = query.iter().map(|&x| x * x).sum::<f32>().sqrt();
        let mut curr_dist = self.asymmetric_node_dist(query, query_norm, curr_ep);

        for lc in (1..=self.max_level).rev() {
            let mut changed = true;
            while changed {
                changed = false;
                for &nb in &self.nodes[curr_ep as usize].neighbors_by_layer[lc] {
                    let d = self.asymmetric_node_dist(query, query_norm, nb);
                    if d < curr_dist {
                        curr_dist = d;
                        curr_ep = nb;
                        changed = true;
                    }
                }
            }
        }

        let base_ef = ef_override
            .unwrap_or(self.config.ef_search)
            .max(top_k * 2)
            .max(16);
        let ef = if allowed_doc_ids.is_some() {
            (base_ef * 3).min(self.nodes.len().max(base_ef))
        } else {
            base_ef
        };

        let candidates = self.search_layer_asymmetric(query, query_norm, &[curr_ep], ef, 0);
        let mut hits = Vec::with_capacity(top_k);
        for cand in candidates {
            let node = &self.nodes[cand.node_id as usize];
            if node.deleted {
                continue;
            }
            if let Some(allowed) = allowed_doc_ids
                && !allowed.contains(&node.doc_id)
            {
                continue;
            }
            let similarity = distance_to_similarity(cand.distance, self.config.metric);
            hits.push(VectorSearchHit {
                doc_id: node.doc_id.clone(),
                distance: cand.distance,
                similarity,
            });
            if hits.len() >= top_k {
                break;
            }
        }
        Ok(hits)
    }

    fn sample_random_level(&mut self) -> usize {
        // Deterministic SplitMix64 step (no `gen` keyword, 100% reproducible)
        self.prng_state = self.prng_state.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.prng_state;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;

        let u = ((z >> 11) as f64) * (1.0 / ((1u64 << 53) as f64));
        let clamped_u = u.clamp(1e-9, 1.0);
        let lvl = (-clamped_u.ln() * self.config.level_lambda).floor() as usize;
        lvl.min(16)
    }

    fn layer_neighbors_cloned(&self, node_id: u32, layer: usize) -> Vec<u32> {
        self.nodes
            .get(node_id as usize)
            .and_then(|n| n.neighbors_by_layer.get(layer))
            .cloned()
            .unwrap_or_default()
    }

    fn symmetric_node_dist(&self, a: u32, b: u32) -> f32 {
        self.nodes[a as usize]
            .quantized
            .symmetric_distance(&self.nodes[b as usize].quantized, self.config.metric)
    }

    fn asymmetric_node_dist(&self, query: &[f32], query_norm: f32, node_id: u32) -> f32 {
        self.nodes[node_id as usize]
            .quantized
            .asymmetric_distance(query, query_norm, self.config.metric)
    }

    fn search_layer_quantized(
        &self,
        target: &QuantizedVectorInt8,
        entry_points: &[u32],
        ef: usize,
        layer: usize,
    ) -> Vec<MinDistCandidate> {
        let mut visited = BTreeSet::new();
        let mut candidates = BinaryHeap::new();
        let mut top_results = BinaryHeap::new();

        for &ep in entry_points {
            if (ep as usize) < self.nodes.len() && visited.insert(ep) {
                let d = target.symmetric_distance(&self.nodes[ep as usize].quantized, self.config.metric);
                candidates.push(MinDistCandidate {
                    node_id: ep,
                    distance: d,
                });
                top_results.push(MaxDistCandidate {
                    node_id: ep,
                    distance: d,
                });
            }
        }

        while let Some(curr) = candidates.pop() {
            if let Some(worst) = top_results.peek()
                && curr.distance > worst.distance
                && top_results.len() >= ef
            {
                break;
            }
            if let Some(neighbors) = self.nodes[curr.node_id as usize].neighbors_by_layer.get(layer)
            {
                for &nb in neighbors {
                    if visited.insert(nb) {
                        let d = target.symmetric_distance(
                            &self.nodes[nb as usize].quantized,
                            self.config.metric,
                        );
                        let accept = top_results.len() < ef
                            || top_results.peek().is_some_and(|w| d < w.distance);
                        if accept {
                            candidates.push(MinDistCandidate {
                                node_id: nb,
                                distance: d,
                            });
                            top_results.push(MaxDistCandidate {
                                node_id: nb,
                                distance: d,
                            });
                            if top_results.len() > ef {
                                top_results.pop();
                            }
                        }
                    }
                }
            }
        }

        let mut sorted: Vec<MinDistCandidate> = top_results
            .into_iter()
            .map(|c| MinDistCandidate {
                node_id: c.node_id,
                distance: c.distance,
            })
            .collect();
        sorted.sort_by(|a, b| a.distance.total_cmp(&b.distance));
        sorted
    }

    fn search_layer_asymmetric(
        &self,
        query: &[f32],
        query_norm: f32,
        entry_points: &[u32],
        ef: usize,
        layer: usize,
    ) -> Vec<MinDistCandidate> {
        let mut visited = BTreeSet::new();
        let mut candidates = BinaryHeap::new();
        let mut top_results = BinaryHeap::new();

        for &ep in entry_points {
            if (ep as usize) < self.nodes.len() && visited.insert(ep) {
                let d = self.asymmetric_node_dist(query, query_norm, ep);
                candidates.push(MinDistCandidate {
                    node_id: ep,
                    distance: d,
                });
                top_results.push(MaxDistCandidate {
                    node_id: ep,
                    distance: d,
                });
            }
        }

        while let Some(curr) = candidates.pop() {
            if let Some(worst) = top_results.peek()
                && curr.distance > worst.distance
                && top_results.len() >= ef
            {
                break;
            }
            if let Some(neighbors) = self.nodes[curr.node_id as usize].neighbors_by_layer.get(layer)
            {
                for &nb in neighbors {
                    if visited.insert(nb) {
                        let d = self.asymmetric_node_dist(query, query_norm, nb);
                        let accept = top_results.len() < ef
                            || top_results.peek().is_some_and(|w| d < w.distance);
                        if accept {
                            candidates.push(MinDistCandidate {
                                node_id: nb,
                                distance: d,
                            });
                            top_results.push(MaxDistCandidate {
                                node_id: nb,
                                distance: d,
                            });
                            if top_results.len() > ef {
                                top_results.pop();
                            }
                        }
                    }
                }
            }
        }

        let mut sorted: Vec<MinDistCandidate> = top_results
            .into_iter()
            .map(|c| MinDistCandidate {
                node_id: c.node_id,
                distance: c.distance,
            })
            .collect();
        sorted.sort_by(|a, b| a.distance.total_cmp(&b.distance));
        sorted
    }

    /// Malkov & Yashunin Algorithm 4: selects up to `max_m` diverse neighbors, preferring edges
    /// reaching distinct angular directions before backfilling with bypassed closer candidates.
    fn select_neighbors_heuristic(
        &self,
        _base: &QuantizedVectorInt8,
        candidates: &[MinDistCandidate],
        max_m: usize,
    ) -> Vec<MinDistCandidate> {
        if candidates.len() <= max_m {
            return candidates.to_vec();
        }
        let mut sorted = candidates.to_vec();
        sorted.sort_by(|a, b| a.distance.total_cmp(&b.distance));

        let mut selected: Vec<MinDistCandidate> = Vec::with_capacity(max_m);
        let mut bypassed: Vec<MinDistCandidate> = Vec::new();

        for cand in sorted {
            if selected.len() >= max_m {
                break;
            }
            let cand_q = &self.nodes[cand.node_id as usize].quantized;
            let diverse = selected.iter().all(|sel| {
                let inter_d = cand_q.symmetric_distance(
                    &self.nodes[sel.node_id as usize].quantized,
                    self.config.metric,
                );
                inter_d >= cand.distance
            });
            if diverse {
                selected.push(cand);
            } else {
                bypassed.push(cand);
            }
        }

        for extra in bypassed {
            if selected.len() >= max_m {
                break;
            }
            selected.push(extra);
        }
        selected
    }

    /// Encodes the entire multi-layer HNSW graph and all INT8 quantized vectors into a compact
    /// binary Little-Endian buffer for SQLite `BLOB` persistence.
    pub fn to_binary_blob(&self) -> Vec<u8> {
        let mut out = Vec::new();
        out.extend_from_slice(&HNSW_BLOB_MAGIC);
        out.push(HNSW_BLOB_VERSION);
        out.push(self.config.metric.to_code());
        out.extend_from_slice(&(self.config.dimension as u32).to_le_bytes());
        out.extend_from_slice(&(self.config.m as u32).to_le_bytes());
        out.extend_from_slice(&(self.config.m_max0 as u32).to_le_bytes());
        out.extend_from_slice(&(self.config.ef_construction as u32).to_le_bytes());
        out.extend_from_slice(&(self.config.ef_search as u32).to_le_bytes());
        out.extend_from_slice(&self.config.level_lambda.to_le_bytes());
        out.extend_from_slice(&self.prng_state.to_le_bytes());
        out.extend_from_slice(&(self.max_level as u32).to_le_bytes());
        match self.entry_point {
            Some(ep) => {
                out.push(1);
                out.extend_from_slice(&ep.to_le_bytes());
            }
            None => {
                out.push(0);
                out.extend_from_slice(&0u32.to_le_bytes());
            }
        }
        out.extend_from_slice(&(self.nodes.len() as u32).to_le_bytes());

        for node in &self.nodes {
            let id_bytes = node.doc_id.as_bytes();
            out.extend_from_slice(&(id_bytes.len() as u32).to_le_bytes());
            out.extend_from_slice(id_bytes);
            out.extend_from_slice(&(node.level as u32).to_le_bytes());
            out.push(u8::from(node.deleted));

            let q_blob = node.quantized.to_sqlite_blob();
            out.extend_from_slice(&(q_blob.len() as u32).to_le_bytes());
            out.extend_from_slice(&q_blob);

            out.extend_from_slice(&(node.neighbors_by_layer.len() as u32).to_le_bytes());
            for layer_nbs in &node.neighbors_by_layer {
                out.extend_from_slice(&(layer_nbs.len() as u32).to_le_bytes());
                for &nb in layer_nbs {
                    out.extend_from_slice(&nb.to_le_bytes());
                }
            }
        }
        out
    }

    /// Decodes a `HnswQuantizedIndex` from its binary SQLite `BLOB` representation.
    pub fn from_binary_blob(blob: &[u8]) -> Result<Self, CognitiveMemoryError> {
        let mut cur = 0usize;
        let read_bytes = |c: &mut usize, len: usize| -> Result<&[u8], CognitiveMemoryError> {
            if *c + len > blob.len() {
                return Err(CognitiveMemoryError::Validation(
                    "unexpected EOF decoding HNSW binary blob".to_owned(),
                ));
            }
            let slice = &blob[*c..*c + len];
            *c += len;
            Ok(slice)
        };
        let read_u8 = |c: &mut usize| -> Result<u8, CognitiveMemoryError> {
            Ok(read_bytes(c, 1)?[0])
        };
        let read_u32 = |c: &mut usize| -> Result<u32, CognitiveMemoryError> {
            let b = read_bytes(c, 4)?;
            Ok(u32::from_le_bytes([b[0], b[1], b[2], b[3]]))
        };
        let read_u64 = |c: &mut usize| -> Result<u64, CognitiveMemoryError> {
            let b = read_bytes(c, 8)?;
            Ok(u64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        };
        let read_f64 = |c: &mut usize| -> Result<f64, CognitiveMemoryError> {
            let b = read_bytes(c, 8)?;
            Ok(f64::from_le_bytes([
                b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
            ]))
        };

        if read_bytes(&mut cur, 4)? != HNSW_BLOB_MAGIC {
            return Err(CognitiveMemoryError::Validation(
                "invalid HNSW blob magic header".to_owned(),
            ));
        }
        let ver = read_u8(&mut cur)?;
        if ver != HNSW_BLOB_VERSION {
            return Err(CognitiveMemoryError::Validation(format!(
                "unsupported HNSW blob version {ver}"
            )));
        }
        let metric = VectorMetric::from_code(read_u8(&mut cur)?)?;
        let dimension = read_u32(&mut cur)? as usize;
        let m = read_u32(&mut cur)? as usize;
        let m_max0 = read_u32(&mut cur)? as usize;
        let ef_construction = read_u32(&mut cur)? as usize;
        let ef_search = read_u32(&mut cur)? as usize;
        let level_lambda = read_f64(&mut cur)?;
        let prng_state = read_u64(&mut cur)?;
        let max_level = read_u32(&mut cur)? as usize;
        let has_ep = read_u8(&mut cur)?;
        let ep_val = read_u32(&mut cur)?;
        let entry_point = if has_ep != 0 { Some(ep_val) } else { None };
        let node_count = read_u32(&mut cur)? as usize;

        let mut nodes = Vec::with_capacity(node_count);
        let mut doc_to_node = BTreeMap::new();
        let mut active_count = 0usize;

        for nid in 0..node_count {
            let id_len = read_u32(&mut cur)? as usize;
            let id_raw = read_bytes(&mut cur, id_len)?;
            let doc_id = std::str::from_utf8(id_raw)
                .map_err(|e| CognitiveMemoryError::Validation(format!("invalid UTF-8 doc_id: {e}")))?
                .to_owned();
            let level = read_u32(&mut cur)? as usize;
            let deleted = read_u8(&mut cur)? != 0;
            let q_len = read_u32(&mut cur)? as usize;
            let q_bytes = read_bytes(&mut cur, q_len)?;
            let quantized = QuantizedVectorInt8::from_sqlite_blob(q_bytes)?;

            let layers_cnt = read_u32(&mut cur)? as usize;
            let mut neighbors_by_layer = Vec::with_capacity(layers_cnt);
            for _ in 0..layers_cnt {
                let nb_cnt = read_u32(&mut cur)? as usize;
                let mut nbs = Vec::with_capacity(nb_cnt);
                for _ in 0..nb_cnt {
                    nbs.push(read_u32(&mut cur)?);
                }
                neighbors_by_layer.push(nbs);
            }

            if !deleted {
                doc_to_node.insert(doc_id.clone(), nid as u32);
                active_count += 1;
            }
            nodes.push(HnswNode {
                doc_id,
                level,
                deleted,
                quantized,
                neighbors_by_layer,
            });
        }

        Ok(Self {
            config: HnswConfig {
                dimension,
                m,
                m_max0,
                ef_construction,
                ef_search,
                level_lambda,
                metric,
                deterministic_seed: prng_state,
            },
            nodes,
            doc_to_node,
            entry_point,
            max_level,
            active_count,
            prng_state,
        })
    }

    /// Persists the binary HNSW + INT8 vector graph into `cm_hnsw_blobs` in SQLite.
    pub fn save_to_sqlite(
        &self,
        conn: &Connection,
        index_name: &str,
    ) -> Result<(), CognitiveMemoryError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS cm_hnsw_blobs (
                index_name      TEXT PRIMARY KEY,
                dimension       INTEGER NOT NULL,
                active_vectors  INTEGER NOT NULL,
                max_level       INTEGER NOT NULL,
                graph_blob      BLOB NOT NULL
            );
            "#,
        )?;
        let blob = self.to_binary_blob();
        conn.execute(
            r#"
            INSERT OR REPLACE INTO cm_hnsw_blobs (
                index_name, dimension, active_vectors, max_level, graph_blob
            ) VALUES (?1, ?2, ?3, ?4, ?5)
            "#,
            params![
                index_name,
                self.config.dimension as i64,
                self.active_count as i64,
                self.max_level as i64,
                blob,
            ],
        )?;
        Ok(())
    }

    /// Loads a persisted `HnswQuantizedIndex` from `cm_hnsw_blobs` if found.
    pub fn load_from_sqlite(
        conn: &Connection,
        index_name: &str,
    ) -> Result<Option<Self>, CognitiveMemoryError> {
        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS cm_hnsw_blobs (
                index_name      TEXT PRIMARY KEY,
                dimension       INTEGER NOT NULL,
                active_vectors  INTEGER NOT NULL,
                max_level       INTEGER NOT NULL,
                graph_blob      BLOB NOT NULL
            );
            "#,
        )?;
        let blob_opt: Option<Vec<u8>> = conn
            .query_row(
                "SELECT graph_blob FROM cm_hnsw_blobs WHERE index_name = ?1",
                params![index_name],
                |row| row.get(0),
            )
            .optional()?;
        match blob_opt {
            Some(bytes) => Ok(Some(Self::from_binary_blob(&bytes)?)),
            None => Ok(None),
        }
    }
}

fn distance_to_similarity(distance: f32, metric: VectorMetric) -> f64 {
    match metric {
        VectorMetric::Cosine => (1.0 - f64::from(distance)).clamp(-1.0, 1.0),
        VectorMetric::NegativeDotProduct => f64::from(-distance),
        VectorMetric::SquaredEuclidean => 1.0 / (1.0 + f64::from(distance.max(0.0)).sqrt()),
    }
}
