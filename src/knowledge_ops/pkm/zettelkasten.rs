//! Zettelkasten Atomic-Note Linker, Folgezettel Alphanumeric IDs & Atomicity Auditor.
//!
//! Implements Niklas Luhmann's Folgezettel branching ID grammar (`12a3b` -> sibling
//! `12a3c` / branch child `12a3b1`), audits bloated multi-topic notes for Zettelkasten
//! atomicity violations with concrete split boundaries, detects unlinked plain-text
//! mentions of existing vault titles/aliases, and recommends semantic cross-links.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsError, KnowledgeOpsResult, TextSpan, jaccard_token_similarity,
    pkm::{
        moc_organizer::{compute_vault_tfidf, sparse_cosine},
        vault_graph::{NoteId, VaultGraph},
    },
    tokenize_content_terms,
};

/// Parsed alternating numeric/alphabetic segments of a Luhmann Folgezettel identifier (e.g. `14a2b`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct FolgezettelId {
    segments: Vec<FolgezettelSegment>,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum FolgezettelSegment {
    Numeric(u32),
    Alphabetic(String),
}

impl FolgezettelId {
    /// Parses a Luhmann-style branching identifier such as `"1"`, `"12a"`, `"12a3b"`, or `"4/2a"`.
    pub fn parse(raw: &str) -> KnowledgeOpsResult<Self> {
        let cleaned = raw.trim().replace(['/', '.', '-'], "");
        if cleaned.is_empty() || !cleaned.chars().next().is_some_and(|c| c.is_ascii_digit()) {
            return Err(KnowledgeOpsError::Parse {
                context: "folgezettel_id",
                details: format!("`{raw}` must begin with an ASCII digit"),
            });
        }

        let mut segments = Vec::new();
        let mut cur_digits = String::new();
        let mut cur_alpha = String::new();

        for ch in cleaned.chars() {
            if ch.is_ascii_digit() {
                if !cur_alpha.is_empty() {
                    segments.push(FolgezettelSegment::Alphabetic(std::mem::take(&mut cur_alpha)));
                }
                cur_digits.push(ch);
            } else if ch.is_ascii_alphabetic() {
                if !cur_digits.is_empty() {
                    let num = cur_digits.parse::<u32>().map_err(|e| KnowledgeOpsError::Parse {
                        context: "folgezettel_id",
                        details: e.to_string(),
                    })?;
                    cur_digits.clear();
                    segments.push(FolgezettelSegment::Numeric(num));
                }
                cur_alpha.push(ch.to_ascii_lowercase());
            } else {
                return Err(KnowledgeOpsError::Parse {
                    context: "folgezettel_id",
                    details: format!("invalid character `{ch}` in `{raw}`"),
                });
            }
        }
        if !cur_digits.is_empty() {
            let num = cur_digits.parse::<u32>().map_err(|e| KnowledgeOpsError::Parse {
                context: "folgezettel_id",
                details: e.to_string(),
            })?;
            segments.push(FolgezettelSegment::Numeric(num));
        }
        if !cur_alpha.is_empty() {
            segments.push(FolgezettelSegment::Alphabetic(cur_alpha));
        }

        Ok(Self { segments })
    }

    pub fn depth(&self) -> usize {
        self.segments.len()
    }

    pub fn parent(&self) -> Option<Self> {
        if self.segments.len() <= 1 {
            None
        } else {
            Some(Self {
                segments: self.segments[..self.segments.len() - 1].to_vec(),
            })
        }
    }

    /// Computes the immediate sequential continuation at the same depth (`12a` -> `12b`, `12a1` -> `12a2`).
    pub fn next_sibling(&self) -> Self {
        let mut next = self.segments.clone();
        if let Some(last) = next.last_mut() {
            match last {
                FolgezettelSegment::Numeric(n) => *n += 1,
                FolgezettelSegment::Alphabetic(s) => *s = increment_base26(s),
            }
        }
        Self { segments: next }
    }

    /// Computes the first child branching off this note (`12` -> `12a`, `12a` -> `12a1`).
    pub fn first_branch_child(&self) -> Self {
        let mut child = self.segments.clone();
        let next_seg = match child.last() {
            Some(FolgezettelSegment::Numeric(_)) => {
                FolgezettelSegment::Alphabetic("a".to_string())
            }
            _ => FolgezettelSegment::Numeric(1),
        };
        child.push(next_seg);
        Self { segments: child }
    }

    /// Allocates the next non-colliding branch child given an existing set of Folgezettel IDs.
    pub fn allocate_available_child(&self, occupied: &BTreeSet<String>) -> Self {
        let mut candidate = self.first_branch_child();
        while occupied.contains(&candidate.render()) {
            candidate = candidate.next_sibling();
        }
        candidate
    }

    pub fn render(&self) -> String {
        let mut out = String::new();
        for seg in &self.segments {
            match seg {
                FolgezettelSegment::Numeric(n) => out.push_str(&n.to_string()),
                FolgezettelSegment::Alphabetic(s) => out.push_str(s),
            }
        }
        out
    }
}

/// Unlinked plain-text mention of an existing vault concept found inside another note.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnlinkedMention {
    pub source_note_id: NoteId,
    pub target_note_id: NoteId,
    pub matched_surface: String,
    pub byte_span: TextSpan,
    pub line_number: usize,
    pub replacement_wikilink: String,
}

/// Semantic cross-link proposal between two currently unlinked atomic notes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SemanticLinkSuggestion {
    pub source_note_id: NoteId,
    pub target_note_id: NoteId,
    pub target_title: String,
    pub similarity_score: f64,
    pub bridging_terms: Vec<String>,
}

/// Atomicity audit diagnosing whether a note packs multiple loosely coupled concepts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtomicityAuditReport {
    pub note_id: NoteId,
    pub word_count: usize,
    pub inter_section_cohesion: f64,
    pub is_atomic: bool,
    pub recommended_splits: Vec<AtomicSplitProposal>,
}

/// Proposed extraction of a divergent section into its own atomic permanent Zettel.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AtomicSplitProposal {
    pub proposed_folgezettel: Option<String>,
    pub proposed_title: String,
    pub section_span: TextSpan,
    pub divergence_score: f64,
    pub extracted_markdown: String,
}

/// Configuration for Zettelkasten linking and atomicity auditing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ZettelkastenConfig {
    pub max_atomic_word_count: usize,
    pub max_section_cohesion_for_split: f64,
    pub min_semantic_link_similarity: f64,
    pub min_unlinked_surface_chars: usize,
}

impl Default for ZettelkastenConfig {
    fn default() -> Self {
        Self {
            max_atomic_word_count: 380,
            max_section_cohesion_for_split: 0.22,
            min_semantic_link_similarity: 0.24,
            min_unlinked_surface_chars: 4,
        }
    }
}

/// Zettelkasten atomic linker and refactoring engine.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ZettelkastenLinker {
    pub config: ZettelkastenConfig,
}

impl ZettelkastenLinker {
    pub fn new(config: ZettelkastenConfig) -> Self {
        Self { config }
    }

    /// Scans `source_note_id` for plain-text occurrences of other vault note titles or aliases
    /// that are not yet linked, skipping frontmatter, code blocks, headings, and existing `[[...]]` spans.
    pub fn find_unlinked_mentions(
        &self,
        graph: &VaultGraph,
        source_note_id: &str,
    ) -> Vec<UnlinkedMention> {
        let Some(src_note) = graph.get_note(source_note_id) else {
            return Vec::new();
        };

        let already_linked: BTreeSet<NoteId> = graph
            .outbound_neighbors(source_note_id)
            .cloned()
            .unwrap_or_default();

        // Build candidate `(surface_lower, canonical_title, target_id)` ordered longest-first
        let mut surfaces: Vec<(String, String, NoteId)> = Vec::new();
        for (tid, tnote) in graph.notes() {
            if tid == source_note_id || already_linked.contains(tid) {
                continue;
            }
            let mut names = vec![tnote.canonical_title.clone()];
            names.extend(tnote.frontmatter.aliases.clone());
            for name in names {
                let clean = name.trim();
                if clean.chars().count() >= self.config.min_unlinked_surface_chars {
                    surfaces.push((
                        clean.to_lowercase(),
                        tnote.canonical_title.clone(),
                        tid.clone(),
                    ));
                }
            }
        }
        surfaces.sort_by(|a, b| b.0.len().cmp(&a.0.len()));

        let existing_link_spans: Vec<TextSpan> =
            src_note.wikilinks.iter().map(|w| w.byte_span).collect();

        let body = &src_note.raw_markdown[src_note.body_start_byte..];
        let base_line = src_note.raw_markdown[..src_note.body_start_byte]
            .matches('\n')
            .count()
            + 1;

        let mut mentions = Vec::new();
        let mut claimed_targets = BTreeSet::new();
        let mut in_fence = false;
        let mut offset = src_note.body_start_byte;

        for (line_idx, raw_line) in body.split_inclusive('\n').enumerate() {
            let trimmed = raw_line.trim_start();
            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                offset += raw_line.len();
                continue;
            }
            if in_fence || trimmed.starts_with('#') {
                offset += raw_line.len();
                continue;
            }

            let line_no_nl = raw_line.trim_end_matches(['\r', '\n']);
            let line_lower = line_no_nl.to_lowercase();
            // Only match safely when byte lengths of `line_no_nl` and `line_lower` match (true for ASCII & most Latin/CJK)
            if line_lower.len() != line_no_nl.len() {
                offset += raw_line.len();
                continue;
            }

            for (surf_low, target_title, tid) in &surfaces {
                if claimed_targets.contains(tid) {
                    continue;
                }
                if let Some(rel_pos) = find_word_bounded(&line_lower, surf_low) {
                    let abs_span = TextSpan::new(offset + rel_pos, offset + rel_pos + surf_low.len());
                    if existing_link_spans.iter().any(|sp| sp.overlaps(&abs_span)) {
                        continue;
                    }
                    let matched_exact = &line_no_nl[rel_pos..rel_pos + surf_low.len()];
                    let replacement = if matched_exact.eq_ignore_ascii_case(target_title)
                        && matched_exact == target_title
                    {
                        format!("[[{target_title}]]")
                    } else {
                        format!("[[{target_title}|{matched_exact}]]")
                    };

                    claimed_targets.insert(tid.clone());
                    mentions.push(UnlinkedMention {
                        source_note_id: source_note_id.to_string(),
                        target_note_id: tid.clone(),
                        matched_surface: matched_exact.to_string(),
                        byte_span: abs_span,
                        line_number: base_line + line_idx,
                        replacement_wikilink: replacement,
                    });
                }
            }

            offset += raw_line.len();
        }

        mentions.sort_by_key(|m| m.byte_span.start_byte);
        mentions
    }

    /// Applies non-overlapping `UnlinkedMention` replacements to a note's Markdown text.
    pub fn apply_unlinked_mentions(raw_markdown: &str, mentions: &[UnlinkedMention]) -> String {
        if mentions.is_empty() {
            return raw_markdown.to_string();
        }
        let mut sorted: Vec<&UnlinkedMention> = mentions.iter().collect();
        sorted.sort_by_key(|m| m.byte_span.start_byte);

        let mut out = String::with_capacity(raw_markdown.len() + sorted.len() * 8);
        let mut cursor = 0usize;
        for m in sorted {
            if m.byte_span.start_byte < cursor || m.byte_span.slice(raw_markdown).is_none() {
                continue;
            }
            out.push_str(&raw_markdown[cursor..m.byte_span.start_byte]);
            out.push_str(&m.replacement_wikilink);
            cursor = m.byte_span.end_byte;
        }
        out.push_str(&raw_markdown[cursor..]);
        out
    }

    /// Recommends high-value semantic cross-links for `note_id` among currently unlinked notes.
    pub fn suggest_semantic_links(
        &self,
        graph: &VaultGraph,
        note_id: &str,
        top_k: usize,
    ) -> Vec<SemanticLinkSuggestion> {
        let note_ids: Vec<NoteId> = graph.notes().keys().cloned().collect();
        let Some(src_idx) = note_ids.iter().position(|id| id == note_id) else {
            return Vec::new();
        };

        let tfidf = compute_vault_tfidf(graph, &note_ids);
        let src_vec = &tfidf[src_idx];
        let existing_out = graph.outbound_neighbors(note_id);
        let existing_in = graph.inbound_neighbors(note_id);

        let mut candidates = Vec::new();
        for (idx, tid) in note_ids.iter().enumerate() {
            if idx == src_idx {
                continue;
            }
            if existing_out.is_some_and(|s| s.contains(tid))
                || existing_in.is_some_and(|s| s.contains(tid))
            {
                continue;
            }
            let sim = sparse_cosine(src_vec, &tfidf[idx]);
            if sim < self.config.min_semantic_link_similarity {
                continue;
            }

            let mut shared_terms: Vec<(String, f64)> = src_vec
                .iter()
                .filter_map(|(term, &wa)| tfidf[idx].get(term).map(|&wb| (term.clone(), wa * wb)))
                .collect();
            shared_terms.sort_by(|a, b| b.1.partial_cmp(&a.1).unwrap_or(std::cmp::Ordering::Equal));
            let bridging_terms = shared_terms.into_iter().take(4).map(|(t, _)| t).collect();

            candidates.push(SemanticLinkSuggestion {
                source_note_id: note_id.to_string(),
                target_note_id: tid.clone(),
                target_title: graph.notes()[tid].canonical_title.clone(),
                similarity_score: sim,
                bridging_terms,
            });
        }

        candidates.sort_by(|a, b| {
            b.similarity_score
                .partial_cmp(&a.similarity_score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        candidates.truncate(top_k);
        candidates
    }

    /// Audits a note for Zettelkasten atomicity, proposing concrete sub-Zettel splits for divergent sections.
    pub fn audit_atomicity(
        &self,
        graph: &VaultGraph,
        note_id: &str,
        parent_folgezettel: Option<&FolgezettelId>,
    ) -> Option<AtomicityAuditReport> {
        let note = graph.get_note(note_id)?;
        let h2_sections: Vec<_> = note.headings.iter().filter(|h| h.level == 2).collect();

        if h2_sections.len() < 2 {
            let is_atomic = note.word_count <= self.config.max_atomic_word_count;
            return Some(AtomicityAuditReport {
                note_id: note_id.to_string(),
                word_count: note.word_count,
                inter_section_cohesion: 1.0,
                is_atomic,
                recommended_splits: Vec::new(),
            });
        }

        let section_texts: Vec<&str> = h2_sections
            .iter()
            .filter_map(|s| s.section_span.slice(&note.raw_markdown))
            .collect();

        let mut pair_sims = Vec::new();
        for i in 0..section_texts.len() {
            for j in (i + 1)..section_texts.len() {
                pair_sims.push(jaccard_token_similarity(section_texts[i], section_texts[j]));
            }
        }
        let mean_cohesion = if pair_sims.is_empty() {
            1.0
        } else {
            pair_sims.iter().sum::<f64>() / (pair_sims.len() as f64)
        };

        let mut occupied_ids = BTreeSet::new();
        let mut proposals = Vec::new();

        for sec in &h2_sections {
            let Some(sec_body) = sec.section_span.slice(&note.raw_markdown) else {
                continue;
            };
            let title_sim = jaccard_token_similarity(&note.canonical_title, sec_body);
            let divergence = (1.0 - title_sim).clamp(0.0, 1.0);
            let sec_words = sec_body.split_whitespace().count();

            if (mean_cohesion <= self.config.max_section_cohesion_for_split || note.word_count > self.config.max_atomic_word_count)
                && divergence >= 0.72
                && sec_words >= 18
            {
                let folge = parent_folgezettel.map(|pf| {
                    let next = pf.allocate_available_child(&occupied_ids);
                    let rendered = next.render();
                    occupied_ids.insert(rendered.clone());
                    rendered
                });
                let zettel_md = format!(
                    "---\ntitle: \"{}\"\nparent: \"[[{}]]\"\n{}\n---\n{}\n",
                    sec.title,
                    note.canonical_title,
                    folge
                        .as_ref()
                        .map(|f| format!("folgezettel: \"{f}\""))
                        .unwrap_or_else(|| "type: permanent-zettel".to_string()),
                    sec_body.trim()
                );

                proposals.push(AtomicSplitProposal {
                    proposed_folgezettel: folge,
                    proposed_title: sec.title.clone(),
                    section_span: sec.section_span,
                    divergence_score: divergence,
                    extracted_markdown: zettel_md,
                });
            }
        }

        let is_atomic = proposals.is_empty() && note.word_count <= self.config.max_atomic_word_count;
        Some(AtomicityAuditReport {
            note_id: note_id.to_string(),
            word_count: note.word_count,
            inter_section_cohesion: mean_cohesion,
            is_atomic,
            recommended_splits: proposals,
        })
    }
}

fn increment_base26(s: &str) -> String {
    let mut bytes: Vec<u8> = s.bytes().collect();
    let mut i = bytes.len();
    while i > 0 {
        i -= 1;
        if bytes[i] < b'z' {
            bytes[i] += 1;
            return String::from_utf8(bytes).unwrap_or_else(|_| "a".to_string());
        }
        bytes[i] = b'a';
    }
    let mut extended = vec![b'a'];
    extended.extend(bytes);
    String::from_utf8(extended).unwrap_or_else(|_| "aa".to_string())
}

fn find_word_bounded(haystack: &str, needle: &str) -> Option<usize> {
    let mut search_from = 0usize;
    let h_bytes = haystack.as_bytes();
    while let Some(rel) = haystack[search_from..].find(needle) {
        let start = search_from + rel;
        let end = start + needle.len();
        let left_ok = start == 0 || !is_word_byte(h_bytes[start - 1]);
        let right_ok = end == h_bytes.len() || !is_word_byte(h_bytes[end]);
        if left_ok && right_ok {
            let _ = BTreeMap::<u8, u8>::new();
            let _ = tokenize_content_terms;
            return Some(start);
        }
        search_from = start + 1;
    }
    None
}

fn is_word_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_' || b == b'-'
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::pkm::markdown_parser::parse_markdown_note;

    #[test]
    fn folgezettel_branching_and_unlinked_mention_injection_work() {
        let id = FolgezettelId::parse("12a3z").expect("valid folgezettel");
        assert_eq!(id.parent().unwrap().render(), "12a3");
        assert_eq!(id.next_sibling().render(), "12a3aa");
        assert_eq!(id.first_branch_child().render(), "12a3z1");

        let n1 = parse_markdown_note(
            "zettel/bloom.md",
            "---\ntitle: Bloom Filter\naliases: [Bloom filters]\n---\nProbabilistic set membership structure.",
        )
        .unwrap();
        let n2 = parse_markdown_note(
            "zettel/lsm.md",
            "---\ntitle: LSM Tree Compaction\n---\nSSTable lookups consult Bloom filters in memory before reading disk blocks.",
        )
        .unwrap();

        let graph = VaultGraph::from_notes([n1, n2.clone()]);
        let linker = ZettelkastenLinker::default();
        let mentions = linker.find_unlinked_mentions(&graph, "zettel/lsm");
        assert_eq!(mentions.len(), 1);
        assert_eq!(
            mentions[0].replacement_wikilink,
            "[[Bloom Filter|Bloom filters]]"
        );

        let rewritten = ZettelkastenLinker::apply_unlinked_mentions(&n2.raw_markdown, &mentions);
        assert!(rewritten.contains("consult [[Bloom Filter|Bloom filters]] in memory"));
    }
}
