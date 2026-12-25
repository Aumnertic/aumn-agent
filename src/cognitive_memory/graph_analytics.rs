//! Graphiti Knowledge Graph Multi-Hop Analytics:
//! 1. Personalized PageRank (PPR) multi-hop retrieval with temporal edge decay, reverse-edge
//!    backpropagation, and shortest-weighted explanation paths.
//! 2. Asynchronous Label Propagation + Louvain Modularity (`Delta Q`) community detection and
//!    automated natural-language community summary synthesis.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::graph_types::{
    CommunityId, CommunitySummary, EntityId, FactAssertion, FactAssertionId, FactObject,
    FactPolarity, GraphEntity,
};
use super::temporal_graph::BiTemporalKnowledgeGraph;
use super::types::current_epoch_ms;

/// Hyperparameters controlling Personalized PageRank multi-hop Knowledge Graph retrieval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PersonalizedPageRankConfig {
    /// Teleportation probability `alpha` back to personalized seed distribution (default `0.18`).
    pub teleport_alpha: f64,
    /// Maximum power-iteration steps (default `35`).
    pub max_iterations: usize,
    /// L1 residual convergence threshold (default `1e-7`).
    pub convergence_tolerance: f64,
    /// Multiplier applied when traversing an edge in reverse (`object -> subject`, default `0.65`).
    pub reverse_edge_discount: f64,
    /// Multiplier applied to historical/superseded assertions when `include_superseded` is enabled.
    pub superseded_edge_discount: f64,
    /// Whether historical superseded assertions participate in random-walk diffusion.
    pub include_superseded: bool,
    /// Exponential half-life (in ms) for temporal valid-from recency weighting (`None` disables decay).
    pub recency_half_life_ms: Option<f64>,
    /// Reference timestamp in ms used to evaluate recency decay.
    pub reference_now_ms: Option<i64>,
}

impl Default for PersonalizedPageRankConfig {
    fn default() -> Self {
        Self {
            teleport_alpha: 0.18,
            max_iterations: 35,
            convergence_tolerance: 1e-7,
            reverse_edge_discount: 0.65,
            superseded_edge_discount: 0.18,
            include_superseded: false,
            recency_half_life_ms: Some(30.0 * 86_400_000.0),
            reference_now_ms: None,
        }
    }
}

/// Single step along a shortest/strongest multi-hop explanation path from a seed entity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ExplanationHop {
    pub from_entity: EntityId,
    pub fact_id: FactAssertionId,
    pub predicate: String,
    pub to_entity: EntityId,
    pub reverse_traversal: bool,
}

/// Ranked entity result returned by Personalized PageRank retrieval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedGraphEntity {
    pub entity: GraphEntity,
    pub ppr_score: f64,
    pub is_seed: bool,
    pub explanation_path: Vec<ExplanationHop>,
}

/// Ranked fact assertion scored by endpoint PPR mass, confidence, and temporal validity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RankedGraphFact {
    pub fact: FactAssertion,
    pub combined_score: f64,
}

/// Complete multi-hop Personalized PageRank retrieval bundle.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PprRetrievalResult {
    pub ranked_entities: Vec<RankedGraphEntity>,
    pub ranked_facts: Vec<RankedGraphFact>,
    pub iterations_executed: usize,
    pub final_l1_residual: f64,
}

/// Executes Personalized PageRank over `graph` starting from `seed_weights`, returning top-ranked
/// multi-hop entities (with explanation paths) and top-ranked relational/literal fact assertions.
pub fn personalized_pagerank_retrieve(
    graph: &BiTemporalKnowledgeGraph,
    seed_weights: &BTreeMap<EntityId, f64>,
    config: &PersonalizedPageRankConfig,
    top_k_entities: usize,
    top_k_facts: usize,
) -> PprRetrievalResult {
    let entities = graph.list_entities();
    let n = entities.len();
    if n == 0 || seed_weights.is_empty() {
        return PprRetrievalResult {
            ranked_entities: Vec::new(),
            ranked_facts: Vec::new(),
            iterations_executed: 0,
            final_l1_residual: 0.0,
        };
    }

    let mut id_to_idx = BTreeMap::new();
    for (idx, ent) in entities.iter().enumerate() {
        id_to_idx.insert(ent.id.clone(), idx);
    }

    // Build normalized teleport vector `p0`
    let mut teleport = vec![0.0_f64; n];
    let mut seed_sum = 0.0_f64;
    for (sid, &w) in seed_weights {
        if w > 0.0
            && let Some(&idx) = id_to_idx.get(sid)
        {
            teleport[idx] += w;
            seed_sum += w;
        }
    }
    if seed_sum <= 1e-12 {
        return PprRetrievalResult {
            ranked_entities: Vec::new(),
            ranked_facts: Vec::new(),
            iterations_executed: 0,
            final_l1_residual: 0.0,
        };
    }
    for val in &mut teleport {
        *val /= seed_sum;
    }

    let now_ms = config.reference_now_ms.unwrap_or_else(current_epoch_ms);

    // Directed weighted adjacency list: `outgoing[u]` holds `(v, weight, fact_id, predicate, is_reverse)`
    let mut outgoing: Vec<Vec<(usize, f64, FactAssertionId, String, bool)>> = vec![Vec::new(); n];
    let mut out_weight_sum = vec![0.0_f64; n];

    for fact in graph.list_facts() {
        if fact.polarity == FactPolarity::Negated {
            continue;
        }
        let is_active = fact.temporal.is_transaction_active();
        if !is_active && !config.include_superseded {
            continue;
        }
        let Some(obj_ent_id) = fact.object.entity_id() else {
            continue;
        };
        let (Some(&u), Some(&v)) = (id_to_idx.get(&fact.subject_id), id_to_idx.get(obj_ent_id))
        else {
            continue;
        };
        if u == v {
            continue;
        }

        let mut base_w = (fact.confidence * fact.weight).max(1e-4);
        if !is_active {
            base_w *= config.superseded_edge_discount;
        }
        if let Some(half_life) = config.recency_half_life_ms
            && half_life > 1.0
        {
            let age_ms = (now_ms - fact.temporal.valid_from_ms).max(0) as f64;
            let decay = (-std::f64::consts::LN_2 * (age_ms / half_life)).exp();
            base_w *= 0.35 + 0.65 * decay;
        }

        outgoing[u].push((
            v,
            base_w,
            fact.id.clone(),
            fact.predicate.clone(),
            false,
        ));
        out_weight_sum[u] += base_w;

        let rev_w = base_w * config.reverse_edge_discount.clamp(0.0, 1.0);
        if rev_w > 1e-6 {
            outgoing[v].push((
                u,
                rev_w,
                fact.id.clone(),
                fact.predicate.clone(),
                true,
            ));
            out_weight_sum[v] += rev_w;
        }
    }

    let alpha = config.teleport_alpha.clamp(0.01, 0.99);
    let mut rank = teleport.clone();
    let mut next_rank = vec![0.0_f64; n];
    let mut iters = 0usize;
    let mut residual = 0.0_f64;

    for step in 0..config.max_iterations.max(1) {
        iters = step + 1;
        let mut dangling_mass = 0.0_f64;
        for u in 0..n {
            if out_weight_sum[u] <= 1e-12 {
                dangling_mass += rank[u];
            }
        }

        for idx in 0..n {
            next_rank[idx] = alpha * teleport[idx] + (1.0 - alpha) * dangling_mass * teleport[idx];
        }
        for u in 0..n {
            let denom = out_weight_sum[u];
            if denom > 1e-12 {
                let factor = (1.0 - alpha) * (rank[u] / denom);
                for (v, w, _, _, _) in &outgoing[u] {
                    next_rank[*v] += factor * (*w);
                }
            }
        }

        residual = rank
            .iter()
            .zip(next_rank.iter())
            .map(|(a, b)| (a - b).abs())
            .sum();
        rank.copy_from_slice(&next_rank);
        if residual <= config.convergence_tolerance {
            break;
        }
    }

    // Reconstruct highest-probability explanation tree from seeds via Dijkstra on `-ln(edge_prob)`
    let parent_hops = compute_explanation_forest(n, &teleport, &outgoing, &out_weight_sum);

    let mut entity_indices: Vec<usize> = (0..n).collect();
    entity_indices.sort_by(|&a, &b| {
        rank[b]
            .total_cmp(&rank[a])
            .then_with(|| entities[a].id.cmp(&entities[b].id))
    });

    let mut ranked_entities = Vec::new();
    for idx in entity_indices.into_iter().take(top_k_entities.max(1)) {
        if rank[idx] <= 1e-12 {
            continue;
        }
        let path = unwind_explanation_path(idx, &parent_hops, &entities);
        ranked_entities.push(RankedGraphEntity {
            entity: entities[idx].clone(),
            ppr_score: rank[idx],
            is_seed: teleport[idx] > 0.0,
            explanation_path: path,
        });
    }

    // Score facts (both relational and literal!) using subject & object PPR scores
    let mut ranked_facts = Vec::new();
    for fact in graph.list_facts() {
        let is_active = fact.temporal.is_transaction_active();
        if !is_active && !config.include_superseded {
            continue;
        }
        let subj_score = id_to_idx
            .get(&fact.subject_id)
            .map(|&i| rank[i])
            .unwrap_or(0.0);
        let obj_score = match &fact.object {
            FactObject::Entity(oid) => id_to_idx.get(oid).map(|&i| rank[i]).unwrap_or(0.0),
            FactObject::Literal(_) => subj_score * 0.55,
        };
        let mass = subj_score + 0.85 * obj_score;
        if mass <= 1e-12 {
            continue;
        }
        let status_mult = if is_active {
            1.0
        } else {
            config.superseded_edge_discount
        };
        let combined = mass * fact.confidence * (0.5 + 0.5 * fact.weight.min(3.0)) * status_mult;
        ranked_facts.push(RankedGraphFact {
            fact: fact.clone(),
            combined_score: combined,
        });
    }

    ranked_facts.sort_by(|a, b| {
        b.combined_score
            .total_cmp(&a.combined_score)
            .then_with(|| a.fact.id.cmp(&b.fact.id))
    });
    ranked_facts.truncate(top_k_facts.max(1));

    PprRetrievalResult {
        ranked_entities,
        ranked_facts,
        iterations_executed: iters,
        final_l1_residual: residual,
    }
}

fn compute_explanation_forest(
    n: usize,
    teleport: &[f64],
    outgoing: &[Vec<(usize, f64, FactAssertionId, String, bool)>],
    out_weight_sum: &[f64],
) -> Vec<Option<(usize, FactAssertionId, String, bool)>> {
    let mut dist = vec![f64::INFINITY; n];
    let mut parent: Vec<Option<(usize, FactAssertionId, String, bool)>> = vec![None; n];
    let mut visited = vec![false; n];

    for u in 0..n {
        if teleport[u] > 0.0 {
            dist[u] = (-teleport[u].ln()).max(0.0);
        }
    }

    for _ in 0..n {
        let mut best_u: Option<usize> = None;
        let mut best_d = f64::INFINITY;
        for (u, &d) in dist.iter().enumerate() {
            if !visited[u] && d < best_d {
                best_d = d;
                best_u = Some(u);
            }
        }
        let Some(u) = best_u else {
            break;
        };
        visited[u] = true;
        let denom = out_weight_sum[u];
        if denom <= 1e-12 {
            continue;
        }
        for (v, w, fid, pred, is_rev) in &outgoing[u] {
            let prob = (*w / denom).clamp(1e-9, 1.0);
            let step_cost = -prob.ln() + 0.05;
            let cand = dist[u] + step_cost;
            if cand + 1e-12 < dist[*v] {
                dist[*v] = cand;
                parent[*v] = Some((u, fid.clone(), pred.clone(), *is_rev));
            }
        }
    }
    parent
}

fn unwind_explanation_path(
    target_idx: usize,
    parent: &[Option<(usize, FactAssertionId, String, bool)>],
    entities: &[&GraphEntity],
) -> Vec<ExplanationHop> {
    let mut hops = Vec::new();
    let mut curr = target_idx;
    let mut guard = 0usize;
    while let Some((prev, fid, pred, is_rev)) = &parent[curr] {
        hops.push(ExplanationHop {
            from_entity: entities[*prev].id.clone(),
            fact_id: fid.clone(),
            predicate: pred.clone(),
            to_entity: entities[curr].id.clone(),
            reverse_traversal: *is_rev,
        });
        curr = *prev;
        guard += 1;
        if guard > 16 {
            break;
        }
    }
    hops.reverse();
    hops
}

/// Configuration for Label Propagation + Louvain Modularity community detection.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommunityDetectionConfig {
    pub max_lpa_rounds: usize,
    pub max_louvain_passes: usize,
    pub resolution_gamma: f64,
    pub min_community_size: usize,
}

impl Default for CommunityDetectionConfig {
    fn default() -> Self {
        Self {
            max_lpa_rounds: 15,
            max_louvain_passes: 12,
            resolution_gamma: 1.0,
            min_community_size: 1,
        }
    }
}

/// Complete partition & community summaries generated over active Knowledge Graph topology.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CommunityDetectionReport {
    pub communities: Vec<CommunitySummary>,
    pub entity_to_community: BTreeMap<EntityId, CommunityId>,
    pub global_modularity_q: f64,
}

/// Detects topological communities in `graph` via deterministic Asynchronous Label Propagation
/// followed by Louvain greedy modularity (`Delta Q`) refinement, then synthesizes human/LLM-readable
/// `CommunitySummary` digests for Graphiti-style global sensemaking.
pub fn detect_and_summarize_communities(
    graph: &BiTemporalKnowledgeGraph,
    config: &CommunityDetectionConfig,
) -> CommunityDetectionReport {
    let entities = graph.list_entities();
    let n = entities.len();
    if n == 0 {
        return CommunityDetectionReport {
            communities: Vec::new(),
            entity_to_community: BTreeMap::new(),
            global_modularity_q: 0.0,
        };
    }

    let mut id_to_idx = BTreeMap::new();
    for (i, ent) in entities.iter().enumerate() {
        id_to_idx.insert(ent.id.clone(), i);
    }

    // Build symmetric undirected weighted adjacency map `adj[u] = BTreeMap<v, weight>`
    let mut adj: Vec<BTreeMap<usize, f64>> = vec![BTreeMap::new(); n];
    let mut degree = vec![0.0_f64; n];
    let mut total_2m = 0.0_f64;

    for fact in graph.list_facts() {
        if !fact.temporal.is_transaction_active() || fact.polarity == FactPolarity::Negated {
            continue;
        }
        let Some(obj_id) = fact.object.entity_id() else {
            continue;
        };
        let (Some(&u), Some(&v)) = (id_to_idx.get(&fact.subject_id), id_to_idx.get(obj_id)) else {
            continue;
        };
        if u == v {
            continue;
        }
        let w = (fact.confidence * fact.weight).max(0.05);
        *adj[u].entry(v).or_insert(0.0) += w;
        *adj[v].entry(u).or_insert(0.0) += w;
        degree[u] += w;
        degree[v] += w;
        total_2m += 2.0 * w;
    }

    let mut comm_of: Vec<usize> = (0..n).collect();

    if total_2m > 1e-12 {
        // Phase 1: Deterministic Asynchronous Label Propagation ordered by descending weighted degree
        let mut node_order: Vec<usize> = (0..n).collect();
        node_order.sort_by(|&a, &b| degree[b].total_cmp(&degree[a]).then_with(|| a.cmp(&b)));

        for _ in 0..config.max_lpa_rounds {
            let mut moved = false;
            for &u in &node_order {
                if adj[u].is_empty() {
                    continue;
                }
                let mut label_weights: BTreeMap<usize, f64> = BTreeMap::new();
                for (&v, &w) in &adj[u] {
                    *label_weights.entry(comm_of[v]).or_insert(0.0) += w;
                }
                if let Some((&best_label, _)) = label_weights.iter().max_by(|a, b| {
                    a.1.total_cmp(b.1)
                        .then_with(|| b.0.cmp(a.0))
                }) && best_label != comm_of[u]
                {
                    comm_of[u] = best_label;
                    moved = true;
                }
            }
            if !moved {
                break;
            }
        }

        // Phase 2: Louvain local modularity optimization (`Delta Q`)
        let mut sigma_tot = vec![0.0_f64; n];
        for u in 0..n {
            sigma_tot[comm_of[u]] += degree[u];
        }
        let gamma = config.resolution_gamma.max(0.1);

        for _ in 0..config.max_louvain_passes {
            let mut improved = false;
            for &u in &node_order {
                let k_u = degree[u];
                if k_u <= 1e-12 {
                    continue;
                }
                let old_c = comm_of[u];
                sigma_tot[old_c] -= k_u;

                let mut comm_edge_w: BTreeMap<usize, f64> = BTreeMap::new();
                comm_edge_w.insert(old_c, 0.0);
                for (&v, &w) in &adj[u] {
                    *comm_edge_w.entry(comm_of[v]).or_insert(0.0) += w;
                }

                let k_u_old = *comm_edge_w.get(&old_c).unwrap_or(&0.0);
                let base_gain = k_u_old - gamma * (sigma_tot[old_c] * k_u) / total_2m;

                let mut best_c = old_c;
                let mut best_delta = 0.0_f64;
                for (&cand_c, &k_u_in) in &comm_edge_w {
                    let gain = (k_u_in - gamma * (sigma_tot[cand_c] * k_u) / total_2m) - base_gain;
                    if gain > best_delta + 1e-10 {
                        best_delta = gain;
                        best_c = cand_c;
                    }
                }

                comm_of[u] = best_c;
                sigma_tot[best_c] += k_u;
                if best_c != old_c {
                    improved = true;
                }
            }
            if !improved {
                break;
            }
        }
    }

    // Group members by canonical community label
    let mut grouped: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
    for (u, &c) in comm_of.iter().enumerate() {
        grouped.entry(c).or_default().push(u);
    }

    let mut sorted_groups: Vec<Vec<usize>> = grouped
        .into_values()
        .filter(|members| members.len() >= config.min_community_size)
        .collect();
    sorted_groups.sort_by(|a, b| b.len().cmp(&a.len()).then_with(|| a[0].cmp(&b[0])));

    let mut communities = Vec::new();
    let mut entity_to_community = BTreeMap::new();
    let mut global_q = 0.0_f64;

    for (c_idx, mut members) in sorted_groups.into_iter().enumerate() {
        let comm_id = CommunityId::from_index(0, c_idx);
        let member_set: BTreeSet<usize> = members.iter().copied().collect();

        // Sort members by internal + total degree descending to identify hub entities
        members.sort_by(|&a, &b| degree[b].total_cmp(&degree[a]).then_with(|| a.cmp(&b)));

        let mut internal_2w = 0.0_f64;
        let mut comm_degree_sum = 0.0_f64;
        for &u in &members {
            comm_degree_sum += degree[u];
            for (&v, &w) in &adj[u] {
                if member_set.contains(&v) {
                    internal_2w += w;
                }
            }
        }
        let q_contrib = if total_2m > 1e-12 {
            (internal_2w / total_2m) - (comm_degree_sum / total_2m).powi(2)
        } else {
            0.0
        };
        global_q += q_contrib;

        // Collect dominant predicates and key facts inside this community
        let mut pred_counts: BTreeMap<String, usize> = BTreeMap::new();
        let mut key_statements: Vec<(f64, String)> = Vec::new();
        for &u in &members {
            let ent_u = entities[u];
            for fact in graph.outgoing_facts(&ent_u.id, None, true) {
                if fact.polarity == FactPolarity::Negated {
                    continue;
                }
                let inside = match &fact.object {
                    FactObject::Entity(oid) => {
                        id_to_idx.get(oid).is_some_and(|v| member_set.contains(v))
                    }
                    FactObject::Literal(_) => true,
                };
                if inside {
                    *pred_counts.entry(fact.predicate.clone()).or_insert(0) += 1;
                    let obj_label = match &fact.object {
                        FactObject::Entity(oid) => graph
                            .get_entity(oid)
                            .map(|e| e.canonical_name.clone())
                            .unwrap_or_else(|| oid.0.clone()),
                        FactObject::Literal(val) => val.as_display_string(),
                    };
                    key_statements.push((
                        fact.confidence * fact.weight,
                        format!(
                            "{} --[{}]--> {}",
                            ent_u.canonical_name, fact.predicate, obj_label
                        ),
                    ));
                }
            }
        }

        let mut pred_vec: Vec<(String, usize)> = pred_counts.into_iter().collect();
        pred_vec.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let dominant_predicates: Vec<String> =
            pred_vec.into_iter().take(5).map(|(p, _)| p).collect();

        key_statements.sort_by(|a, b| b.0.total_cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
        let top_facts_preview: Vec<String> = key_statements
            .into_iter()
            .take(5)
            .map(|(_, s)| s)
            .collect();

        let member_entities: Vec<EntityId> =
            members.iter().map(|&u| entities[u].id.clone()).collect();
        for eid in &member_entities {
            entity_to_community.insert(eid.clone(), comm_id.clone());
        }
        let hub_entities: Vec<EntityId> = member_entities.iter().take(3).cloned().collect();
        let hub_names: Vec<String> = members
            .iter()
            .take(3)
            .map(|&u| format!("{} ({})", entities[u].canonical_name, entities[u].kind.as_tag()))
            .collect();

        let summary_markdown = if top_facts_preview.is_empty() {
            format!(
                "### Community `{}` ({} entities)\n- **Hubs**: {}",
                comm_id,
                member_entities.len(),
                hub_names.join(", ")
            )
        } else {
            format!(
                "### Community `{}` ({} entities | ΔQ={:.3})\n- **Hubs**: {}\n- **Dominant Relations**: {}\n- **Core Facts**: {}",
                comm_id,
                member_entities.len(),
                q_contrib,
                hub_names.join(", "),
                dominant_predicates.join(", "),
                top_facts_preview.join("; ")
            )
        };

        communities.push(CommunitySummary {
            id: comm_id,
            level: 0,
            member_entities,
            hub_entities,
            dominant_predicates,
            internal_edge_weight: internal_2w * 0.5,
            modularity_contribution: q_contrib,
            summary_markdown,
            generated_at_ms: current_epoch_ms(),
        });
    }

    CommunityDetectionReport {
        communities,
        entity_to_community,
        global_modularity_q: global_q,
    }
}
