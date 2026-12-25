//! Map-of-Content (MOC) Auto-Organizer & Thematic Community Synthesizer.
//!
//! Combines structural wikilink adjacency, shared hierarchical tags, and TF-IDF
//! lexical cosine similarity into a weighted knowledge affinity graph, runs
//! deterministic weighted label propagation to partition notes into thematic
//! communities, orders notes along a foundational-to-exploratory reading curriculum,
//! and synthesizes or incrementally updates Obsidian Map-of-Content (`MOC`) notes.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    pkm::vault_graph::{NoteId, VaultGraph},
    tokenize_content_terms,
};

/// Tuning weights governing thematic clustering and MOC synthesis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MocOrganizerConfig {
    pub link_affinity_weight: f64,
    pub tag_affinity_weight: f64,
    pub lexical_tfidf_weight: f64,
    pub min_edge_affinity: f64,
    pub min_cluster_size: usize,
    pub label_propagation_iters: usize,
}

impl Default for MocOrganizerConfig {
    fn default() -> Self {
        Self {
            link_affinity_weight: 0.50,
            tag_affinity_weight: 0.30,
            lexical_tfidf_weight: 0.20,
            min_edge_affinity: 0.14,
            min_cluster_size: 2,
            label_propagation_iters: 18,
        }
    }
}

/// Curated role of a note within a Map-of-Content reading sequence.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MocEntryRole {
    /// High-inbound foundational concept or prerequisite definition.
    FoundationalAnchor,
    /// Multi-outbound synthesis hub connecting multiple sub-concepts.
    SynthesisBridge,
    /// Specific application, benchmark, or leaf exploration note.
    DeepExploration,
}

/// Single note entry organized inside a synthesized Map-of-Content.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MocNoteEntry {
    pub note_id: NoteId,
    pub title: String,
    pub role: MocEntryRole,
    pub authority_rank: f64,
    pub primary_tags: Vec<String>,
    pub summary_line: String,
}

/// Synthesized Map-of-Content document for one discovered thematic community.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SynthesizedMoc {
    pub moc_slug: String,
    pub suggested_vault_path: String,
    pub theme_title: String,
    pub dominant_tags: Vec<String>,
    pub internal_cohesion: f64,
    pub entries: Vec<MocNoteEntry>,
    pub unresolved_frontier_links: Vec<String>,
    pub markdown: String,
}

/// Inbox triage recommendation routing an unorganized/orphan note to its highest-affinity MOC.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InboxTriageSuggestion {
    pub note_id: NoteId,
    pub note_title: String,
    pub target_moc_slug: String,
    pub target_moc_title: String,
    pub affinity_score: f64,
    pub shared_concepts: Vec<String>,
}

/// Auto-organizer discovering thematic MOCs and triaging unfiled notes.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct MocAutoOrganizer {
    pub config: MocOrganizerConfig,
}

impl MocAutoOrganizer {
    pub fn new(config: MocOrganizerConfig) -> Self {
        Self { config }
    }

    /// Discovers thematic communities across `graph` and synthesizes structured MOC Markdown files.
    pub fn generate_mocs(&self, graph: &VaultGraph) -> Vec<SynthesizedMoc> {
        let note_ids: Vec<NoteId> = graph.notes().keys().cloned().collect();
        let n = note_ids.len();
        if n < self.config.min_cluster_size {
            return Vec::new();
        }

        let tfidf_vecs = compute_vault_tfidf(graph, &note_ids);
        let affinity_adj = self.build_affinity_adjacency(graph, &note_ids, &tfidf_vecs);
        let labels = run_weighted_label_propagation(n, &affinity_adj, self.config.label_propagation_iters);

        let mut raw_clusters: BTreeMap<usize, Vec<usize>> = BTreeMap::new();
        for (idx, &lbl) in labels.iter().enumerate() {
            raw_clusters.entry(lbl).or_default().push(idx);
        }

        let topo = graph.analyze_topology(n);
        let metrics_by_id: BTreeMap<&str, _> = topo
            .top_authorities
            .iter()
            .map(|m| (m.note_id.as_str(), m))
            .collect();

        let mut mocs = Vec::new();
        for members in raw_clusters.values() {
            if members.len() < self.config.min_cluster_size {
                continue;
            }
            let moc = self.build_single_moc(
                graph,
                &note_ids,
                members,
                &affinity_adj,
                &tfidf_vecs,
                &metrics_by_id,
            );
            mocs.push(moc);
        }

        mocs.sort_by(|a, b| {
            b.entries
                .len()
                .cmp(&a.entries.len())
                .then_with(|| a.moc_slug.cmp(&b.moc_slug))
        });
        mocs
    }

    /// Recommends target MOC placements for orphan or unfiled inbox notes.
    pub fn triage_unfiled_notes(
        &self,
        graph: &VaultGraph,
        mocs: &[SynthesizedMoc],
    ) -> Vec<InboxTriageSuggestion> {
        if mocs.is_empty() {
            return Vec::new();
        }
        let assigned: BTreeSet<&str> = mocs
            .iter()
            .flat_map(|m| m.entries.iter().map(|e| e.note_id.as_str()))
            .collect();

        let mut suggestions = Vec::new();
        for (nid, note) in graph.notes() {
            let is_inbox = nid.starts_with("inbox/") || !assigned.contains(nid.as_str());
            if !is_inbox {
                continue;
            }

            let note_terms: BTreeSet<String> =
                tokenize_content_terms(&note.raw_markdown[note.body_start_byte..])
                    .into_iter()
                    .collect();

            let mut best: Option<(f64, &SynthesizedMoc, Vec<String>)> = None;
            for moc in mocs {
                if moc.entries.iter().any(|e| &e.note_id == nid) {
                    continue;
                }
                let mut moc_terms = BTreeSet::new();
                for tag in &moc.dominant_tags {
                    for seg in tag.split('/') {
                        moc_terms.insert(seg.to_string());
                    }
                }
                for entry in &moc.entries {
                    for tok in tokenize_content_terms(&entry.title) {
                        moc_terms.insert(tok);
                    }
                }

                let shared: Vec<String> = note_terms
                    .intersection(&moc_terms)
                    .take(5)
                    .cloned()
                    .collect();
                let tag_hits = note
                    .expanded_tags
                    .iter()
                    .filter(|t| moc.dominant_tags.contains(*t))
                    .count() as f64;
                let score = (shared.len() as f64 * 0.14) + (tag_hits * 0.35);

                if score > 0.10 && best.as_ref().is_none_or(|b| score > b.0) {
                    best = Some((score, moc, shared));
                }
            }

            if let Some((score, target, shared)) = best {
                suggestions.push(InboxTriageSuggestion {
                    note_id: nid.clone(),
                    note_title: note.canonical_title.clone(),
                    target_moc_slug: target.moc_slug.clone(),
                    target_moc_title: target.theme_title.clone(),
                    affinity_score: score.min(1.0),
                    shared_concepts: shared,
                });
            }
        }

        suggestions.sort_by(|a, b| {
            b.affinity_score
                .partial_cmp(&a.affinity_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        suggestions
    }

    /// Incrementally updates an existing MOC Markdown document, preserving user-authored notes
    /// outside the `<!-- moc:auto:start --> ... <!-- moc:auto:end -->` managed block.
    pub fn merge_into_existing_moc(&self, existing_markdown: &str, moc: &SynthesizedMoc) -> String {
        const START_MARKER: &str = "<!-- moc:auto:start -->";
        const END_MARKER: &str = "<!-- moc:auto:end -->";

        let auto_block = extract_auto_section(&moc.markdown, START_MARKER, END_MARKER)
            .unwrap_or(moc.markdown.as_str());

        if let (Some(s_idx), Some(e_idx)) = (
            existing_markdown.find(START_MARKER),
            existing_markdown.find(END_MARKER),
        ) && s_idx < e_idx
        {
            let after_end = e_idx + END_MARKER.len();
            let mut merged = String::with_capacity(existing_markdown.len() + auto_block.len());
            merged.push_str(&existing_markdown[..s_idx]);
            merged.push_str(auto_block);
            merged.push_str(&existing_markdown[after_end..]);
            return merged;
        }

        format!("{}\n\n{auto_block}\n", existing_markdown.trim_end())
    }

    fn build_affinity_adjacency(
        &self,
        graph: &VaultGraph,
        note_ids: &[NoteId],
        tfidf_vecs: &[BTreeMap<String, f64>],
    ) -> Vec<Vec<(usize, f64)>> {
        let n = note_ids.len();
        let mut adj = vec![Vec::new(); n];

        for i in 0..n {
            for j in (i + 1)..n {
                let id_a = &note_ids[i];
                let id_b = &note_ids[j];
                let note_a = &graph.notes()[id_a];
                let note_b = &graph.notes()[id_b];

                let a_links_b = graph
                    .outbound_neighbors(id_a)
                    .is_some_and(|s| s.contains(id_b));
                let b_links_a = graph
                    .outbound_neighbors(id_b)
                    .is_some_and(|s| s.contains(id_a));
                let link_score = match (a_links_b, b_links_a) {
                    (true, true) => 1.0,
                    (true, false) | (false, true) => 0.72,
                    (false, false) => {
                        // Co-citation / bibliographic coupling bonus
                        let shared_neighbors = match (
                            graph.outbound_neighbors(id_a),
                            graph.outbound_neighbors(id_b),
                        ) {
                            (Some(oa), Some(ob)) => oa.intersection(ob).count(),
                            _ => 0,
                        };
                        (shared_neighbors as f64 * 0.25).min(0.50)
                    }
                };

                let tag_score = if note_a.expanded_tags.is_empty() || note_b.expanded_tags.is_empty()
                {
                    0.0
                } else {
                    let inter = note_a
                        .expanded_tags
                        .intersection(&note_b.expanded_tags)
                        .count() as f64;
                    let union = note_a
                        .expanded_tags
                        .union(&note_b.expanded_tags)
                        .count() as f64;
                    if union > 0.0 { inter / union } else { 0.0 }
                };

                let lex_score = sparse_cosine(&tfidf_vecs[i], &tfidf_vecs[j]);
                let weight = self.config.link_affinity_weight * link_score
                    + self.config.tag_affinity_weight * tag_score
                    + self.config.lexical_tfidf_weight * lex_score;

                if weight >= self.config.min_edge_affinity {
                    adj[i].push((j, weight));
                    adj[j].push((i, weight));
                }
            }
        }
        adj
    }

    fn build_single_moc(
        &self,
        graph: &VaultGraph,
        note_ids: &[NoteId],
        members: &[usize],
        affinity_adj: &[Vec<(usize, f64)>],
        tfidf_vecs: &[BTreeMap<String, f64>],
        metrics_by_id: &BTreeMap<&str, &crate::knowledge_ops::pkm::vault_graph::NoteGraphMetrics>,
    ) -> SynthesizedMoc {
        let member_set: BTreeSet<usize> = members.iter().copied().collect();

        // Compute internal cohesion (mean intra-cluster affinity over possible pairs)
        let mut weight_sum = 0.0;
        for &u in members {
            for &(v, w) in &affinity_adj[u] {
                if u < v && member_set.contains(&v) {
                    weight_sum += w;
                }
            }
        }
        let possible_pairs = (members.len() * members.len().saturating_sub(1)) / 2;
        let internal_cohesion = if possible_pairs == 0 {
            1.0
        } else {
            (weight_sum / (possible_pairs as f64)).clamp(0.0, 1.0)
        };

        // Infer dominant tags and top TF-IDF theme keywords
        let mut tag_freq: BTreeMap<String, usize> = BTreeMap::new();
        let mut term_mass: BTreeMap<String, f64> = BTreeMap::new();
        let mut unresolved_frontier = BTreeSet::new();

        for &idx in members {
            let nid = &note_ids[idx];
            let note = &graph.notes()[nid];
            for t in &note.explicit_tags {
                *tag_freq.entry(t.clone()).or_insert(0) += 1;
            }
            for (term, &score) in &tfidf_vecs[idx] {
                *term_mass.entry(term.clone()).or_insert(0.0) += score;
            }
            for wl in &note.wikilinks {
                if graph.resolve_target(&wl.target_note).is_none() {
                    unresolved_frontier.insert(wl.target_note.clone());
                }
            }
        }

        let mut sorted_tags: Vec<(String, usize)> = tag_freq.into_iter().collect();
        sorted_tags.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        let dominant_tags: Vec<String> = sorted_tags.into_iter().take(4).map(|(t, _)| t).collect();

        let mut sorted_terms: Vec<(String, f64)> = term_mass.into_iter().collect();
        sorted_terms.sort_by(|a, b| {
            b.1.partial_cmp(&a.1)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.0.cmp(&b.0))
        });

        let theme_words: Vec<String> = if let Some(first_tag) = dominant_tags.first() {
            first_tag
                .split('/')
                .map(capitalize_word)
                .collect()
        } else {
            sorted_terms
                .iter()
                .take(2)
                .map(|(w, _)| capitalize_word(w))
                .collect()
        };
        let theme_base = if theme_words.is_empty() {
            "Knowledge Cluster".to_string()
        } else {
            theme_words.join(" & ")
        };
        let theme_title = format!("{theme_base} — Map of Content");
        let moc_slug = theme_base
            .to_lowercase()
            .chars()
            .map(|c| if c.is_alphanumeric() { c } else { '-' })
            .collect::<String>()
            .split('-')
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join("-");

        // Classify each member note into FoundationalAnchor, SynthesisBridge, or DeepExploration
        let mut entries = Vec::with_capacity(members.len());
        for &idx in members {
            let nid = &note_ids[idx];
            let note = &graph.notes()[nid];
            let (in_deg, out_deg, pr) = metrics_by_id
                .get(nid.as_str())
                .map(|m| (m.inbound_backlinks, m.outbound_resolved_links, m.pagerank))
                .unwrap_or((0, 0, 0.0));

            let role = if in_deg >= 2 && in_deg >= out_deg {
                MocEntryRole::FoundationalAnchor
            } else if out_deg >= 2 {
                MocEntryRole::SynthesisBridge
            } else {
                MocEntryRole::DeepExploration
            };

            let summary_line = extract_first_prose_line(&note.raw_markdown[note.body_start_byte..]);
            entries.push(MocNoteEntry {
                note_id: nid.clone(),
                title: note.canonical_title.clone(),
                role,
                authority_rank: pr,
                primary_tags: note.explicit_tags.iter().take(3).cloned().collect(),
                summary_line,
            });
        }

        // Reading order: FoundationalAnchor -> SynthesisBridge -> DeepExploration, then authority descending
        entries.sort_by(|a, b| {
            role_order(a.role)
                .cmp(&role_order(b.role))
                .then_with(|| {
                    b.authority_rank
                        .partial_cmp(&a.authority_rank)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.title.cmp(&b.title))
        });

        let unresolved_vec: Vec<String> = unresolved_frontier.into_iter().take(6).collect();
        let markdown = render_moc_markdown(&theme_title, &dominant_tags, internal_cohesion, &entries, &unresolved_vec);

        SynthesizedMoc {
            suggested_vault_path: format!("moc/{moc_slug}-moc.md"),
            moc_slug,
            theme_title,
            dominant_tags,
            internal_cohesion,
            entries,
            unresolved_frontier_links: unresolved_vec,
            markdown,
        }
    }
}

fn role_order(role: MocEntryRole) -> u8 {
    match role {
        MocEntryRole::FoundationalAnchor => 0,
        MocEntryRole::SynthesisBridge => 1,
        MocEntryRole::DeepExploration => 2,
    }
}

fn render_moc_markdown(
    title: &str,
    tags: &[String],
    cohesion: f64,
    entries: &[MocNoteEntry],
    unresolved: &[String],
) -> String {
    let mut md = String::with_capacity(1536);
    let _ = writeln!(md, "---");
    let _ = writeln!(md, "title: \"{title}\"");
    let _ = writeln!(md, "type: moc");
    if !tags.is_empty() {
        let _ = writeln!(md, "tags: [{}]", tags.join(", "));
    }
    let _ = writeln!(md, "---");
    let _ = writeln!(md, "# {title}");
    let _ = writeln!(md);
    let _ = writeln!(md, "<!-- moc:auto:start -->");
    let _ = writeln!(
        md,
        "> Cluster cohesion: {:.2} | Curated notes: {}",
        cohesion,
        entries.len()
    );
    let _ = writeln!(md);

    for (section_label, target_role) in [
        ("Foundational Concepts", MocEntryRole::FoundationalAnchor),
        ("Synthesis & Architecture Hubs", MocEntryRole::SynthesisBridge),
        ("Applied Explorations & Notes", MocEntryRole::DeepExploration),
    ] {
        let group: Vec<&MocNoteEntry> = entries.iter().filter(|e| e.role == target_role).collect();
        if group.is_empty() {
            continue;
        }
        let _ = writeln!(md, "## {section_label}");
        for item in group {
            if item.summary_line.is_empty() {
                let _ = writeln!(md, "- [[{}]]", item.title);
            } else {
                let _ = writeln!(md, "- [[{}]] — {}", item.title, item.summary_line);
            }
        }
        let _ = writeln!(md);
    }

    if !unresolved.is_empty() {
        let _ = writeln!(md, "## Open Frontier (Unwritten Seeds)");
        for seed in unresolved {
            let _ = writeln!(md, "- [[{seed}]]");
        }
        let _ = writeln!(md);
    }
    let _ = writeln!(md, "<!-- moc:auto:end -->");
    md
}

fn extract_auto_section<'a>(md: &'a str, start: &str, end: &str) -> Option<&'a str> {
    let s = md.find(start)?;
    let e = md.find(end)? + end.len();
    if s < e { Some(&md[s..e]) } else { None }
}

fn extract_first_prose_line(body: &str) -> String {
    for line in body.lines() {
        let t = line.trim();
        if t.is_empty() || t.starts_with('#') || t.starts_with("```") || t.contains("::") {
            continue;
        }
        let clean = t.trim_start_matches(['-', '*', '>', ' ']).trim();
        if clean.len() >= 12 {
            let truncated: String = clean.chars().take(95).collect();
            return truncated;
        }
    }
    String::new()
}

fn capitalize_word(w: &str) -> String {
    let mut chars = w.chars();
    match chars.next() {
        None => String::new(),
        Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
    }
}

pub fn compute_vault_tfidf(
    graph: &VaultGraph,
    note_ids: &[NoteId],
) -> Vec<BTreeMap<String, f64>> {
    let n = note_ids.len() as f64;
    let tokenized: Vec<Vec<String>> = note_ids
        .iter()
        .map(|id| {
            let note = &graph.notes()[id];
            tokenize_content_terms(&format!(
                "{} {}",
                note.canonical_title,
                &note.raw_markdown[note.body_start_byte..]
            ))
        })
        .collect();

    let mut df: BTreeMap<String, usize> = BTreeMap::new();
    for toks in &tokenized {
        let uniq: BTreeSet<&str> = toks.iter().map(String::as_str).collect();
        for u in uniq {
            *df.entry(u.to_string()).or_insert(0) += 1;
        }
    }

    tokenized
        .into_iter()
        .map(|toks| {
            let mut tf: BTreeMap<String, usize> = BTreeMap::new();
            let total = toks.len().max(1) as f64;
            for t in toks {
                *tf.entry(t).or_insert(0) += 1;
            }
            let mut vec = BTreeMap::new();
            for (term, cnt) in tf {
                let term_df = *df.get(&term).unwrap_or(&1) as f64;
                let idf = (1.0 + n / term_df).ln();
                vec.insert(term, (cnt as f64 / total) * idf);
            }
            vec
        })
        .collect()
}

pub fn sparse_cosine(a: &BTreeMap<String, f64>, b: &BTreeMap<String, f64>) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    let (smaller, larger) = if a.len() <= b.len() { (a, b) } else { (b, a) };
    let mut dot = 0.0;
    for (k, &va) in smaller {
        if let Some(&vb) = larger.get(k) {
            dot += va * vb;
        }
    }
    if dot <= 0.0 {
        return 0.0;
    }
    let norm_a = a.values().map(|v| v * v).sum::<f64>().sqrt();
    let norm_b = b.values().map(|v| v * v).sum::<f64>().sqrt();
    let denom = norm_a * norm_b;
    if denom <= 1e-12 { 0.0 } else { (dot / denom).clamp(0.0, 1.0) }
}

fn run_weighted_label_propagation(
    n: usize,
    adj: &[Vec<(usize, f64)>],
    iterations: usize,
) -> Vec<usize> {
    let mut labels: Vec<usize> = (0..n).collect();
    for _ in 0..iterations {
        let mut changed = false;
        for u in 0..n {
            if adj[u].is_empty() {
                continue;
            }
            let mut weight_by_label: BTreeMap<usize, f64> = BTreeMap::new();
            for &(v, w) in &adj[u] {
                *weight_by_label.entry(labels[v]).or_insert(0.0) += w;
            }
            // Deterministic tie-breaking prefers smaller label index
            if let Some((&best_lbl, _)) = weight_by_label.iter().max_by(|a, b| {
                a.1.partial_cmp(b.1)
                    .unwrap_or(std::cmp::Ordering::Equal)
                    .then_with(|| b.0.cmp(a.0))
            }) && best_lbl != labels[u]
            {
                labels[u] = best_lbl;
                changed = true;
            }
        }
        if !changed {
            break;
        }
    }
    labels
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::pkm::markdown_parser::parse_markdown_note;

    #[test]
    fn clusters_two_distinct_topics_into_mocs_and_preserves_user_prose_on_merge() {
        let notes = [
            parse_markdown_note(
                "db/mvcc.md",
                "---\ntitle: MVCC Concurrency\ntags: [database/storage]\n---\nSnapshot isolation avoids read locks.",
            )
            .unwrap(),
            parse_markdown_note(
                "db/wal.md",
                "---\ntitle: Write-Ahead Logging\ntags: [database/storage]\n---\nSequential log durability complements [[MVCC Concurrency]].",
            )
            .unwrap(),
            parse_markdown_note(
                "ml/attention.md",
                "---\ntitle: Scaled Dot-Product Attention\ntags: [ml/transformers]\n---\nQuery key value matrix softmax scaling.",
            )
            .unwrap(),
            parse_markdown_note(
                "ml/kv_cache.md",
                "---\ntitle: Transformer KV Cache\ntags: [ml/transformers]\n---\nAutoregressive decoding caches tensors from [[Scaled Dot-Product Attention]].",
            )
            .unwrap(),
        ];

        let graph = VaultGraph::from_notes(notes);
        let organizer = MocAutoOrganizer::default();
        let mocs = organizer.generate_mocs(&graph);
        assert_eq!(mocs.len(), 2);

        let existing = "# Custom Header\nMy personal preface.\n\n<!-- moc:auto:start -->\nOLD\n<!-- moc:auto:end -->\n\nMy personal footer.";
        let merged = organizer.merge_into_existing_moc(existing, &mocs[0]);
        assert!(merged.contains("My personal preface."));
        assert!(merged.contains("My personal footer."));
        assert!(!merged.contains("\nOLD\n"));
    }
}
