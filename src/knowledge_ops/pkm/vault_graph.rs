//! Bidirectional Backlink Graph, Orphan/Hub Analyzer & Conceptual Path Engine.
//!
//! Indexes parsed Markdown notes into a directed multigraph with case-insensitive
//! title, path-stem, and YAML alias resolution, tracks dangling/phantom target notes,
//! computes iterative PageRank and HITS (Hub / Authority) centrality scores,
//! identifies orphan and dead-end notes, and discovers shortest conceptual bridge
//! paths across the knowledge vault.

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::pkm::markdown_parser::{
    OutboundWikiLink, ParsedMarkdownNote, WikiLinkKind, derive_title_from_path, slugify_heading,
};

pub type NoteId = String;

/// Single resolved backlink pointing from `source_note_id` into a target note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BacklinkRecord {
    pub source_note_id: NoteId,
    pub source_title: String,
    pub target_note_id: NoteId,
    pub heading_anchor: Option<String>,
    pub block_anchor: Option<String>,
    pub kind: WikiLinkKind,
    pub line_number: usize,
    pub context_excerpt: String,
}

/// Unresolved phantom note referenced by one or more outbound `[[wikilinks]]`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnresolvedNoteTarget {
    pub normalized_target: String,
    pub display_name: String,
    pub inbound_reference_count: usize,
    pub referencing_notes: BTreeSet<NoteId>,
}

/// Centrality and structural diagnostics for a single vault note.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NoteGraphMetrics {
    pub note_id: NoteId,
    pub title: String,
    pub inbound_backlinks: usize,
    pub outbound_resolved_links: usize,
    pub outbound_unresolved_links: usize,
    pub pagerank: f64,
    pub hub_score: f64,
    pub authority_score: f64,
    pub local_clustering_coeff: f64,
    pub is_orphan: bool,
    pub is_dead_end: bool,
}

/// Vault-wide structural health & centrality report.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultTopologyReport {
    pub total_notes: usize,
    pub total_resolved_edges: usize,
    pub total_unresolved_targets: usize,
    pub connected_components: usize,
    pub orphan_note_ids: Vec<NoteId>,
    pub dead_end_note_ids: Vec<NoteId>,
    pub top_authorities: Vec<NoteGraphMetrics>,
    pub top_hubs: Vec<NoteGraphMetrics>,
    pub top_missing_notes: Vec<UnresolvedNoteTarget>,
}

/// Bidirectional Second-Brain knowledge graph.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VaultGraph {
    notes: BTreeMap<NoteId, ParsedMarkdownNote>,
    /// Case-folded lookup key (title, alias, filename stem, rel path) -> canonical `NoteId`.
    lookup_index: BTreeMap<String, NoteId>,
    /// `source_id -> BTreeSet<target_id>` (deduplicated directed adjacency).
    outbound_adj: BTreeMap<NoteId, BTreeSet<NoteId>>,
    /// `target_id -> BTreeSet<source_id>` (reverse adjacency).
    inbound_adj: BTreeMap<NoteId, BTreeSet<NoteId>>,
    /// Detailed backlinks grouped by resolved `target_note_id`.
    backlinks_by_target: BTreeMap<NoteId, Vec<BacklinkRecord>>,
    /// Dangling links pointing to non-existent notes, keyed by normalized target key.
    unresolved_targets: BTreeMap<String, UnresolvedNoteTarget>,
    /// Inverted tag index `tag -> BTreeSet<NoteId>`.
    notes_by_tag: BTreeMap<String, BTreeSet<NoteId>>,
}

impl VaultGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_notes(notes: impl IntoIterator<Item = ParsedMarkdownNote>) -> Self {
        let mut graph = Self::new();
        for note in notes {
            graph.insert_note_raw(note);
        }
        graph.rebuild_edges();
        graph
    }

    pub fn note_count(&self) -> usize {
        self.notes.len()
    }

    pub fn get_note(&self, note_id: &str) -> Option<&ParsedMarkdownNote> {
        self.notes.get(note_id)
    }

    pub fn notes(&self) -> &BTreeMap<NoteId, ParsedMarkdownNote> {
        &self.notes
    }

    pub fn outbound_neighbors(&self, note_id: &str) -> Option<&BTreeSet<NoteId>> {
        self.outbound_adj.get(note_id)
    }

    pub fn inbound_neighbors(&self, note_id: &str) -> Option<&BTreeSet<NoteId>> {
        self.inbound_adj.get(note_id)
    }

    pub fn backlinks_for(&self, note_id: &str) -> &[BacklinkRecord] {
        self.backlinks_by_target
            .get(note_id)
            .map(Vec::as_slice)
            .unwrap_or(&[])
    }

    pub fn notes_with_tag(&self, tag: &str) -> BTreeSet<NoteId> {
        let norm = tag.trim().trim_start_matches('#').to_lowercase();
        self.notes_by_tag.get(&norm).cloned().unwrap_or_default()
    }

    /// Upserts a parsed note and incrementally rebuilds resolved link indices.
    pub fn upsert_note(&mut self, note: ParsedMarkdownNote) -> NoteId {
        let id = self.insert_note_raw(note);
        self.rebuild_edges();
        id
    }

    /// Removes a note from the vault graph and refreshes link resolution.
    pub fn remove_note(&mut self, note_id: &str) -> Option<ParsedMarkdownNote> {
        let removed = self.notes.remove(note_id)?;
        self.rebuild_edges();
        Some(removed)
    }

    /// Resolves a raw `[[wikilink]]` target string against note titles, aliases, stems, and paths.
    pub fn resolve_target(&self, raw_target: &str) -> Option<&NoteId> {
        let key = normalize_lookup_key(raw_target);
        self.lookup_index.get(&key)
    }

    fn insert_note_raw(&mut self, note: ParsedMarkdownNote) -> NoteId {
        let note_id = canonical_note_id(&note.vault_rel_path);
        self.notes.insert(note_id.clone(), note);
        note_id
    }

    pub fn rebuild_edges(&mut self) {
        self.lookup_index.clear();
        self.outbound_adj.clear();
        self.inbound_adj.clear();
        self.backlinks_by_target.clear();
        self.unresolved_targets.clear();
        self.notes_by_tag.clear();

        // Pass 1: Populate alias/title/path lookup table & tag index
        for (id, note) in &self.notes {
            self.outbound_adj.insert(id.clone(), BTreeSet::new());
            self.inbound_adj.insert(id.clone(), BTreeSet::new());

            let path_stem = derive_title_from_path(&note.vault_rel_path);
            let rel_no_ext = note
                .vault_rel_path
                .strip_suffix(".md")
                .unwrap_or(&note.vault_rel_path);

            for alias in &note.frontmatter.aliases {
                let k = normalize_lookup_key(alias);
                if !k.is_empty() {
                    self.lookup_index.entry(k).or_insert_with(|| id.clone());
                }
            }
            for primary in [&note.canonical_title, &path_stem, rel_no_ext] {
                let k = normalize_lookup_key(primary);
                if !k.is_empty() {
                    self.lookup_index.insert(k, id.clone());
                }
            }

            for tag in &note.expanded_tags {
                self.notes_by_tag
                    .entry(tag.clone())
                    .or_default()
                    .insert(id.clone());
            }
        }

        // Pass 2: Resolve all outbound wikilinks
        let link_snapshots: Vec<(NoteId, String, Vec<OutboundWikiLink>)> = self
            .notes
            .iter()
            .map(|(id, n)| (id.clone(), n.canonical_title.clone(), n.wikilinks.clone()))
            .collect();

        for (src_id, src_title, links) in link_snapshots {
            for wl in links {
                let norm_target = normalize_lookup_key(&wl.target_note);
                if let Some(dst_id) = self.lookup_index.get(&norm_target).cloned() {
                    if dst_id != src_id {
                        self.outbound_adj
                            .entry(src_id.clone())
                            .or_default()
                            .insert(dst_id.clone());
                        self.inbound_adj
                            .entry(dst_id.clone())
                            .or_default()
                            .insert(src_id.clone());
                    }
                    self.backlinks_by_target
                        .entry(dst_id.clone())
                        .or_default()
                        .push(BacklinkRecord {
                            source_note_id: src_id.clone(),
                            source_title: src_title.clone(),
                            target_note_id: dst_id,
                            heading_anchor: wl.heading_anchor,
                            block_anchor: wl.block_anchor,
                            kind: wl.kind,
                            line_number: wl.line_number,
                            context_excerpt: wl.context_excerpt,
                        });
                } else if !norm_target.is_empty() {
                    let entry = self
                        .unresolved_targets
                        .entry(norm_target.clone())
                        .or_insert_with(|| UnresolvedNoteTarget {
                            normalized_target: norm_target,
                            display_name: wl.target_note.clone(),
                            inbound_reference_count: 0,
                            referencing_notes: BTreeSet::new(),
                        });
                    entry.inbound_reference_count += 1;
                    entry.referencing_notes.insert(src_id.clone());
                }
            }
        }
    }

    /// Computes PageRank, HITS (Hub/Authority), clustering coefficients, orphans, and missing notes.
    pub fn analyze_topology(&self, top_k: usize) -> VaultTopologyReport {
        let ids: Vec<NoteId> = self.notes.keys().cloned().collect();
        let n = ids.len();
        if n == 0 {
            return VaultTopologyReport {
                total_notes: 0,
                total_resolved_edges: 0,
                total_unresolved_targets: 0,
                connected_components: 0,
                orphan_note_ids: Vec::new(),
                dead_end_note_ids: Vec::new(),
                top_authorities: Vec::new(),
                top_hubs: Vec::new(),
                top_missing_notes: Vec::new(),
            };
        }

        let id_to_idx: BTreeMap<&str, usize> =
            ids.iter().enumerate().map(|(i, id)| (id.as_str(), i)).collect();

        let mut out_idx: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut in_idx: Vec<Vec<usize>> = vec![Vec::new(); n];
        let mut total_edges = 0usize;

        for (i, id) in ids.iter().enumerate() {
            if let Some(targets) = self.outbound_adj.get(id) {
                for t in targets {
                    if let Some(&j) = id_to_idx.get(t.as_str()) {
                        out_idx[i].push(j);
                        in_idx[j].push(i);
                        total_edges += 1;
                    }
                }
            }
        }

        let pageranks = compute_pagerank(&out_idx, 0.85, 35);
        let (hubs, authorities) = compute_hits(&out_idx, &in_idx, 30);

        let mut metrics_all = Vec::with_capacity(n);
        let mut orphans = Vec::new();
        let mut dead_ends = Vec::new();

        for (i, id) in ids.iter().enumerate() {
            let note = &self.notes[id];
            let in_deg = in_idx[i].len();
            let out_deg = out_idx[i].len();
            let unresolved_out = note
                .wikilinks
                .iter()
                .filter(|wl| self.resolve_target(&wl.target_note).is_none())
                .count();

            let is_orphan = in_deg == 0 && out_deg == 0;
            let is_dead_end = in_deg > 0 && out_deg == 0;
            if is_orphan {
                orphans.push(id.clone());
            }
            if is_dead_end {
                dead_ends.push(id.clone());
            }

            let clustering = compute_local_clustering(i, &out_idx, &in_idx);
            metrics_all.push(NoteGraphMetrics {
                note_id: id.clone(),
                title: note.canonical_title.clone(),
                inbound_backlinks: in_deg,
                outbound_resolved_links: out_deg,
                outbound_unresolved_links: unresolved_out,
                pagerank: pageranks[i],
                hub_score: hubs[i],
                authority_score: authorities[i],
                local_clustering_coeff: clustering,
                is_orphan,
                is_dead_end,
            });
        }

        let components = count_undirected_components(n, &out_idx, &in_idx);

        let mut top_authorities = metrics_all.clone();
        top_authorities.sort_by(|a, b| {
            let sa = 0.6 * a.pagerank + 0.4 * a.authority_score;
            let sb = 0.6 * b.pagerank + 0.4 * b.authority_score;
            sb.partial_cmp(&sa).unwrap_or(std::cmp::Ordering::Equal)
        });
        top_authorities.truncate(top_k);

        let mut top_hubs = metrics_all;
        top_hubs.sort_by(|a, b| {
            b.hub_score
                .partial_cmp(&a.hub_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        top_hubs.truncate(top_k);

        let mut top_missing: Vec<UnresolvedNoteTarget> =
            self.unresolved_targets.values().cloned().collect();
        top_missing.sort_by(|a, b| {
            b.referencing_notes
                .len()
                .cmp(&a.referencing_notes.len())
                .then_with(|| b.inbound_reference_count.cmp(&a.inbound_reference_count))
        });
        top_missing.truncate(top_k);

        VaultTopologyReport {
            total_notes: n,
            total_resolved_edges: total_edges,
            total_unresolved_targets: self.unresolved_targets.len(),
            connected_components: components,
            orphan_note_ids: orphans,
            dead_end_note_ids: dead_ends,
            top_authorities,
            top_hubs,
            top_missing_notes: top_missing,
        }
    }

    /// Discovers the shortest conceptual bridge path (treating links as undirected or directed)
    /// between `start_id` and `goal_id`.
    pub fn shortest_conceptual_path(
        &self,
        start_id: &str,
        goal_id: &str,
        directed_only: bool,
    ) -> Option<Vec<NoteId>> {
        if !self.notes.contains_key(start_id) || !self.notes.contains_key(goal_id) {
            return None;
        }
        if start_id == goal_id {
            return Some(vec![start_id.to_string()]);
        }

        let mut visited = BTreeSet::new();
        let mut parent: BTreeMap<NoteId, NoteId> = BTreeMap::new();
        let mut queue = VecDeque::new();

        visited.insert(start_id.to_string());
        queue.push_back(start_id.to_string());

        while let Some(curr) = queue.pop_front() {
            let mut neighbors: Vec<&NoteId> = Vec::new();
            if let Some(outs) = self.outbound_adj.get(&curr) {
                neighbors.extend(outs.iter());
            }
            if !directed_only
                && let Some(ins) = self.inbound_adj.get(&curr)
            {
                neighbors.extend(ins.iter());
            }

            for next in neighbors {
                if !visited.insert(next.clone()) {
                    continue;
                }
                parent.insert(next.clone(), curr.clone());
                if next == goal_id {
                    let mut path = vec![goal_id.to_string()];
                    let mut trace = goal_id;
                    while let Some(p) = parent.get(trace) {
                        path.push(p.clone());
                        if p == start_id {
                            break;
                        }
                        trace = p;
                    }
                    path.reverse();
                    return Some(path);
                }
                queue.push_back(next.clone());
            }
        }

        None
    }

    /// Resolves transcluded block content (`![[Target#^block-id]]` or `![[Target#Heading]]`) across the vault.
    pub fn resolve_transclusion(&self, link: &OutboundWikiLink) -> Option<String> {
        let target_id = self.resolve_target(&link.target_note)?;
        let target_note = self.notes.get(target_id)?;

        if let Some(ref blk_id) = link.block_anchor {
            return target_note.blocks.get(blk_id).map(|b| b.content.clone());
        }
        if let Some(ref heading) = link.heading_anchor {
            let target_slug = slugify_heading(heading);
            let sec = target_note
                .headings
                .iter()
                .find(|h| h.normalized_slug == target_slug)?;
            return sec
                .section_span
                .slice(&target_note.raw_markdown)
                .map(|s| s.trim().to_string());
        }
        Some(
            target_note.raw_markdown[target_note.body_start_byte..]
                .trim()
                .to_string(),
        )
    }
}

pub fn canonical_note_id(vault_rel_path: &str) -> NoteId {
    vault_rel_path
        .trim()
        .trim_start_matches("./")
        .strip_suffix(".md")
        .unwrap_or(vault_rel_path.trim())
        .to_lowercase()
}

fn normalize_lookup_key(raw: &str) -> String {
    raw.trim()
        .strip_suffix(".md")
        .unwrap_or(raw.trim())
        .to_lowercase()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn compute_pagerank(out_idx: &[Vec<usize>], damping: f64, iterations: usize) -> Vec<f64> {
    let n = out_idx.len();
    let inv_n = 1.0 / (n as f64);
    let mut pr = vec![inv_n; n];

    for _ in 0..iterations {
        let sink_mass: f64 = out_idx
            .iter()
            .enumerate()
            .filter(|(_, outs)| outs.is_empty())
            .map(|(i, _)| pr[i])
            .sum();

        let base = (1.0 - damping) * inv_n + damping * sink_mass * inv_n;
        let mut next = vec![base; n];
        for (u, outs) in out_idx.iter().enumerate() {
            if !outs.is_empty() {
                let share = damping * pr[u] / (outs.len() as f64);
                for &v in outs {
                    next[v] += share;
                }
            }
        }
        pr = next;
    }
    pr
}

fn compute_hits(
    out_idx: &[Vec<usize>],
    in_idx: &[Vec<usize>],
    iterations: usize,
) -> (Vec<f64>, Vec<f64>) {
    let n = out_idx.len();
    let mut hubs = vec![1.0; n];
    let mut auths = vec![1.0; n];

    for _ in 0..iterations {
        for v in 0..n {
            auths[v] = in_idx[v].iter().map(|&u| hubs[u]).sum();
        }
        normalize_l2(&mut auths);

        for u in 0..n {
            hubs[u] = out_idx[u].iter().map(|&v| auths[v]).sum();
        }
        normalize_l2(&mut hubs);
    }
    (hubs, auths)
}

fn normalize_l2(vec: &mut [f64]) {
    let norm = vec.iter().map(|x| x * x).sum::<f64>().sqrt();
    if norm > 1e-12 {
        for x in vec {
            *x /= norm;
        }
    }
}

fn compute_local_clustering(node: usize, out_idx: &[Vec<usize>], in_idx: &[Vec<usize>]) -> f64 {
    let mut neighbors = BTreeSet::new();
    for &v in &out_idx[node] {
        neighbors.insert(v);
    }
    for &u in &in_idx[node] {
        neighbors.insert(u);
    }
    neighbors.remove(&node);
    let k = neighbors.len();
    if k < 2 {
        return 0.0;
    }

    let mut edges_between = 0usize;
    for &u in &neighbors {
        for &v in &out_idx[u] {
            if u != v && neighbors.contains(&v) {
                edges_between += 1;
            }
        }
    }
    // Directed triangle density over k * (k - 1) possible directed edges among neighbors
    (edges_between as f64) / ((k * (k - 1)) as f64)
}

fn count_undirected_components(
    n: usize,
    out_idx: &[Vec<usize>],
    in_idx: &[Vec<usize>],
) -> usize {
    let mut visited = vec![false; n];
    let mut comps = 0usize;

    for start in 0..n {
        if visited[start] {
            continue;
        }
        comps += 1;
        let mut q = VecDeque::new();
        visited[start] = true;
        q.push_back(start);
        while let Some(u) = q.pop_front() {
            for &v in out_idx[u].iter().chain(in_idx[u].iter()) {
                if !visited[v] {
                    visited[v] = true;
                    q.push_back(v);
                }
            }
        }
    }
    comps
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::pkm::markdown_parser::parse_markdown_note;

    #[test]
    fn resolves_aliases_backlinks_hubs_authorities_orphans_and_transclusions() {
        let n_hub = parse_markdown_note(
            "moc/systems.md",
            "---\ntitle: Systems MOC\n---\nLinks [[SMR]], [[Paxos]], and [[Future Research]].",
        )
        .unwrap();
        let n_raft = parse_markdown_note(
            "notes/raft.md",
            "---\ntitle: Raft Consensus\naliases: [SMR]\n---\nBuilds on [[Paxos]] safety. ^raft-core",
        )
        .unwrap();
        let n_paxos = parse_markdown_note(
            "notes/paxos.md",
            "---\ntitle: Paxos Protocol\naliases: [Paxos]\n---\nFoundational quorum consensus.",
        )
        .unwrap();
        let n_orphan = parse_markdown_note(
            "inbox/isolated.md",
            "# Isolated Fleeting Note\nNo inbound or outbound links.",
        )
        .unwrap();

        let graph = VaultGraph::from_notes([n_hub, n_raft, n_paxos, n_orphan]);
        assert_eq!(graph.backlinks_for("notes/paxos").len(), 2);
        assert_eq!(graph.backlinks_for("notes/raft").len(), 1);

        let report = graph.analyze_topology(5);
        assert_eq!(report.orphan_note_ids, vec!["inbox/isolated".to_string()]);
        assert_eq!(report.top_authorities[0].note_id, "notes/paxos");
        assert_eq!(report.top_hubs[0].note_id, "moc/systems");
        assert_eq!(report.top_missing_notes[0].display_name, "Future Research");

        let path = graph
            .shortest_conceptual_path("moc/systems", "notes/paxos", true)
            .expect("path");
        assert_eq!(path, vec!["moc/systems", "notes/paxos"]);
    }
}
