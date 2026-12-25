//! Spaced-Repetition Flashcard Extractor for Obsidian & Logseq Notes.
//!
//! Extracts atomic study cards from reading and permanent notes across four
//! native syntaxes while ignoring fenced code blocks:
//! 1. Single-line `Prompt :: Answer`
//! 2. Bidirectional `Term ::: Definition` (emits paired forward + reverse siblings)
//! 3. Multi-line `#flashcard` / `#card` blocks separated by a standalone `?` line
//! 4. Cloze deletions: Anki `{{c1::target::optional hint}}` and Obsidian `==highlight==`
//!
//! Assigns sibling group IDs so daily scheduling can bury sibling cards on the same day.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    deterministic_digest_hex,
    pkm::{markdown_parser::ParsedMarkdownNote, vault_graph::NoteId},
};

pub type CardId = String;

/// Structural archetype of an extracted flashcard.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum FlashcardKind {
    BasicForward,
    BasicReverse,
    MultiLineQa,
    ClozeDeletion { cloze_index: u16 },
}

/// Extracted flashcard linked back to its originating vault note, heading, and line.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedFlashcard {
    pub card_id: CardId,
    /// Shared across forward/reverse pairs or multiple clozes from the same fact for sibling burying.
    pub sibling_group_id: String,
    pub source_note_id: NoteId,
    pub source_note_title: String,
    pub heading_breadcrumb: Vec<String>,
    pub block_anchor: Option<String>,
    pub kind: FlashcardKind,
    pub front_prompt: String,
    pub back_answer: String,
    pub tags: BTreeSet<String>,
    pub source_line: usize,
}

/// Options controlling flashcard extraction from vault notes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FlashcardExtractorConfig {
    /// Extract Obsidian `==highlight==` spans as cloze cards when the line/paragraph carries `#flashcard` or `#cloze`.
    pub require_tag_for_highlight_cloze: bool,
    /// Automatically include note-level expanded tags on every extracted card.
    pub inherit_note_tags: bool,
}

impl Default for FlashcardExtractorConfig {
    fn default() -> Self {
        Self {
            require_tag_for_highlight_cloze: true,
            inherit_note_tags: true,
        }
    }
}

/// Flashcard parser scanning `ParsedMarkdownNote` bodies.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FlashcardExtractor {
    pub config: FlashcardExtractorConfig,
}

impl FlashcardExtractor {
    pub fn new(config: FlashcardExtractorConfig) -> Self {
        Self { config }
    }

    pub fn extract_from_note(
        &self,
        note_id: &str,
        note: &ParsedMarkdownNote,
    ) -> Vec<ExtractedFlashcard> {
        let body = &note.raw_markdown[note.body_start_byte..];
        let base_line = note.raw_markdown[..note.body_start_byte]
            .matches('\n')
            .count()
            + 1;

        let base_tags: BTreeSet<String> = if self.config.inherit_note_tags {
            note.expanded_tags.clone()
        } else {
            BTreeSet::new()
        };

        let lines: Vec<&str> = body.lines().collect();
        let mut cards = Vec::new();
        let mut heading_stack: Vec<(u8, String)> = Vec::new();
        let mut in_fence = false;
        let mut idx = 0usize;

        while idx < lines.len() {
            let raw_line = lines[idx];
            let trimmed = raw_line.trim();
            let abs_line = base_line + idx;

            if trimmed.starts_with("```") || trimmed.starts_with("~~~") {
                in_fence = !in_fence;
                idx += 1;
                continue;
            }
            if in_fence || trimmed.is_empty() {
                idx += 1;
                continue;
            }

            // Track heading breadcrumb
            if let Some((lvl, title)) = parse_heading_quick(trimmed) {
                while heading_stack.last().is_some_and(|(l, _)| *l >= lvl) {
                    heading_stack.pop();
                }
                heading_stack.push((lvl, title));
                idx += 1;
                continue;
            }

            let breadcrumb: Vec<String> = heading_stack.iter().map(|(_, t)| t.clone()).collect();
            let (clean_line, explicit_sr_anchor, block_id) = strip_trailing_anchors(trimmed);

            // 1. Check Anki-style `{{c1::answer::hint}}` cloze syntax (unconditional)
            if clean_line.contains("{{c") && clean_line.contains("::") && clean_line.contains("}}")
            {
                let clozes = extract_anki_clozes(
                    note_id,
                    &note.canonical_title,
                    &breadcrumb,
                    block_id.clone(),
                    explicit_sr_anchor.as_deref(),
                    &clean_line,
                    &base_tags,
                    abs_line,
                );
                if !clozes.is_empty() {
                    cards.extend(clozes);
                    idx += 1;
                    continue;
                }
            }

            // 2. Check Obsidian `==highlight==` cloze syntax
            let has_cloze_tag = clean_line.contains("#flashcard")
                || clean_line.contains("#cloze")
                || note.expanded_tags.contains("flashcard")
                || note.expanded_tags.contains("cloze");
            if clean_line.matches("==").count() >= 2
                && (!self.config.require_tag_for_highlight_cloze || has_cloze_tag)
            {
                let hl_clozes = extract_highlight_clozes(
                    note_id,
                    &note.canonical_title,
                    &breadcrumb,
                    block_id.clone(),
                    explicit_sr_anchor.as_deref(),
                    &clean_line,
                    &base_tags,
                    abs_line,
                );
                if !hl_clozes.is_empty() {
                    cards.extend(hl_clozes);
                    idx += 1;
                    continue;
                }
            }

            // 3. Check bidirectional `Term ::: Definition`
            if let Some((lhs, rhs)) = split_inline_separator(&clean_line, " ::: ") {
                let sib_group = make_sibling_group_id(note_id, explicit_sr_anchor.as_deref(), &lhs, &rhs);
                let fwd_id = make_card_id(&sib_group, "fwd");
                let rev_id = make_card_id(&sib_group, "rev");

                cards.push(ExtractedFlashcard {
                    card_id: fwd_id,
                    sibling_group_id: sib_group.clone(),
                    source_note_id: note_id.to_string(),
                    source_note_title: note.canonical_title.clone(),
                    heading_breadcrumb: breadcrumb.clone(),
                    block_anchor: block_id.clone(),
                    kind: FlashcardKind::BasicForward,
                    front_prompt: lhs.clone(),
                    back_answer: rhs.clone(),
                    tags: base_tags.clone(),
                    source_line: abs_line,
                });
                cards.push(ExtractedFlashcard {
                    card_id: rev_id,
                    sibling_group_id: sib_group,
                    source_note_id: note_id.to_string(),
                    source_note_title: note.canonical_title.clone(),
                    heading_breadcrumb: breadcrumb,
                    block_anchor: block_id,
                    kind: FlashcardKind::BasicReverse,
                    front_prompt: rhs,
                    back_answer: lhs,
                    tags: base_tags.clone(),
                    source_line: abs_line,
                });
                idx += 1;
                continue;
            }

            // 4. Check forward `Question :: Answer` (spaced ` :: ` distinguishes cards from Dataview `key:: val`)
            if let Some((lhs, rhs)) = split_inline_separator(&clean_line, " :: ") {
                let sib_group = make_sibling_group_id(note_id, explicit_sr_anchor.as_deref(), &lhs, &rhs);
                let card_id = make_card_id(&sib_group, "basic");
                cards.push(ExtractedFlashcard {
                    card_id,
                    sibling_group_id: sib_group,
                    source_note_id: note_id.to_string(),
                    source_note_title: note.canonical_title.clone(),
                    heading_breadcrumb: breadcrumb,
                    block_anchor: block_id,
                    kind: FlashcardKind::BasicForward,
                    front_prompt: lhs,
                    back_answer: rhs,
                    tags: base_tags.clone(),
                    source_line: abs_line,
                });
                idx += 1;
                continue;
            }

            // 5. Check multi-line Q / `?` / A block
            if idx + 2 < lines.len() && lines[idx + 1].trim() == "?" {
                let q_was_bullet = clean_line.starts_with("- ") || clean_line.starts_with("* ");
                let question = strip_inline_card_tags(
                    clean_line.trim_start_matches(['-', '*', ' ', '\t']),
                );
                let mut answer_lines = Vec::new();
                let mut scan = idx + 2;
                while scan < lines.len() {
                    let al = lines[scan].trim();
                    let starts_sibling_bullet = !answer_lines.is_empty()
                        && q_was_bullet
                        && (al.starts_with("- ") || al.starts_with("* "));
                    let is_next_card = !answer_lines.is_empty()
                        && (al.contains(" :: ")
                            || al.contains(" ::: ")
                            || al.contains("{{c")
                            || al.contains("#cloze")
                            || al.contains("#flashcard"));
                    if al.is_empty()
                        || al.starts_with('#')
                        || al.starts_with("```")
                        || starts_sibling_bullet
                        || is_next_card
                    {
                        break;
                    }
                    answer_lines.push(al);
                    scan += 1;
                }
                if !question.is_empty() && !answer_lines.is_empty() {
                    let answer_raw = answer_lines.join("\n");
                    let (answer_clean, ans_anchor, ans_blk) = strip_trailing_anchors(&answer_raw);
                    let anchor = explicit_sr_anchor.or(ans_anchor);
                    let sib_group =
                        make_sibling_group_id(note_id, anchor.as_deref(), &question, &answer_clean);
                    let card_id = make_card_id(&sib_group, "ml");
                    cards.push(ExtractedFlashcard {
                        card_id,
                        sibling_group_id: sib_group,
                        source_note_id: note_id.to_string(),
                        source_note_title: note.canonical_title.clone(),
                        heading_breadcrumb: breadcrumb,
                        block_anchor: block_id.or(ans_blk),
                        kind: FlashcardKind::MultiLineQa,
                        front_prompt: question,
                        back_answer: answer_clean,
                        tags: base_tags.clone(),
                        source_line: abs_line,
                    });
                    idx = scan;
                    continue;
                }
            }

            idx += 1;
        }

        cards
    }
}

fn parse_heading_quick(trimmed: &str) -> Option<(u8, String)> {
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let rest = &trimmed[hashes..];
    if !rest.starts_with(' ') {
        return None;
    }
    Some((hashes as u8, rest.trim().to_string()))
}

fn strip_trailing_anchors(line: &str) -> (String, Option<String>, Option<String>) {
    let mut working = line.trim().to_string();
    let mut sr_anchor = None;

    // Extract optional `<!-- sr:ANCHOR -->` HTML comment
    if let (Some(c_start), Some(c_end)) = (working.find("<!--"), working.find("-->"))
        && c_start < c_end
    {
        let inside = working[c_start + 4..c_end].trim();
        if let Some(sr) = inside.strip_prefix("sr:") {
            sr_anchor = Some(sr.trim().to_string());
        }
        let mut combined = String::new();
        combined.push_str(working[..c_start].trim_end());
        let tail = working[c_end + 3..].trim();
        if !tail.is_empty() {
            combined.push(' ');
            combined.push_str(tail);
        }
        working = combined;
    }

    // Extract trailing ` ^block-id`
    let mut block_id = None;
    if let Some(caret) = working.rfind(" ^") {
        let candidate = &working[caret + 2..];
        if !candidate.is_empty()
            && candidate
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            block_id = Some(candidate.to_string());
            working.truncate(caret);
            working = working.trim_end().to_string();
        }
    }

    (working, sr_anchor, block_id)
}

fn split_inline_separator(line: &str, sep: &str) -> Option<(String, String)> {
    let stripped = line.trim_start_matches(['-', '*', ' ', '\t']);
    let (lhs, rhs) = stripped.split_once(sep)?;
    let q = strip_inline_card_tags(lhs);
    let a = strip_inline_card_tags(rhs);
    if q.is_empty() || a.is_empty() {
        None
    } else {
        Some((q, a))
    }
}

fn strip_inline_card_tags(text: &str) -> String {
    text.split_whitespace()
        .filter(|&tok| !matches!(tok, "#flashcard" | "#card" | "#cloze"))
        .collect::<Vec<_>>()
        .join(" ")
}

#[allow(clippy::too_many_arguments)]
fn extract_anki_clozes(
    note_id: &str,
    note_title: &str,
    breadcrumb: &[String],
    block_id: Option<String>,
    sr_anchor: Option<&str>,
    line: &str,
    tags: &BTreeSet<String>,
    source_line: usize,
) -> Vec<ExtractedFlashcard> {
    #[derive(Clone)]
    struct ClozeSpan {
        start: usize,
        end: usize,
        index: u16,
        answer: String,
        hint: Option<String>,
    }

    let clean = strip_inline_card_tags(line);
    let clean = clean.trim_start_matches(['-', '*', ' ']);
    let mut spans = Vec::new();
    let mut cursor = 0usize;

    while let Some(rel_open) = clean[cursor..].find("{{c") {
        let open = cursor + rel_open;
        let Some(rel_close) = clean[open + 3..].find("}}") else {
            break;
        };
        let close = open + 3 + rel_close;
        let body = &clean[open + 3..close];
        if let Some((num_str, rest)) = body.split_once("::")
            && let Ok(c_idx) = num_str.parse::<u16>()
        {
            let (ans, hint) = match rest.split_once("::") {
                Some((a, h)) => (a.trim().to_string(), Some(h.trim().to_string())),
                None => (rest.trim().to_string(), None),
            };
            if !ans.is_empty() {
                spans.push(ClozeSpan {
                    start: open,
                    end: close + 2,
                    index: c_idx,
                    answer: ans,
                    hint,
                });
            }
        }
        cursor = close + 2;
    }

    if spans.is_empty() {
        return Vec::new();
    }

    let sib_group = make_sibling_group_id(note_id, sr_anchor, clean, "anki-cloze");
    let mut by_index: BTreeMap<u16, Vec<&ClozeSpan>> = BTreeMap::new();
    for sp in &spans {
        by_index.entry(sp.index).or_default().push(sp);
    }

    let mut out = Vec::new();
    for (active_idx, group_spans) in by_index {
        let mut front = String::new();
        let mut pos = 0usize;
        for sp in &spans {
            front.push_str(&clean[pos..sp.start]);
            if sp.index == active_idx {
                match &sp.hint {
                    Some(h) => front.push_str(&format!("[...:{h}]")),
                    None => front.push_str("[...]"),
                }
            } else {
                front.push_str(&sp.answer);
            }
            pos = sp.end;
        }
        front.push_str(&clean[pos..]);

        let answers: Vec<&str> = group_spans.iter().map(|s| s.answer.as_str()).collect();
        let back = answers.join("; ");
        let card_id = make_card_id(&sib_group, &format!("c{active_idx}"));

        out.push(ExtractedFlashcard {
            card_id,
            sibling_group_id: sib_group.clone(),
            source_note_id: note_id.to_string(),
            source_note_title: note_title.to_string(),
            heading_breadcrumb: breadcrumb.to_vec(),
            block_anchor: block_id.clone(),
            kind: FlashcardKind::ClozeDeletion {
                cloze_index: active_idx,
            },
            front_prompt: front,
            back_answer: back,
            tags: tags.clone(),
            source_line,
        });
    }
    out
}

#[allow(clippy::too_many_arguments)]
fn extract_highlight_clozes(
    note_id: &str,
    note_title: &str,
    breadcrumb: &[String],
    block_id: Option<String>,
    sr_anchor: Option<&str>,
    line: &str,
    tags: &BTreeSet<String>,
    source_line: usize,
) -> Vec<ExtractedFlashcard> {
    let clean = strip_inline_card_tags(line);
    let clean = clean.trim_start_matches(['-', '*', ' ']);

    let mut spans: Vec<(usize, usize, String)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_open) = clean[cursor..].find("==") {
        let open = cursor + rel_open;
        let Some(rel_close) = clean[open + 2..].find("==") else {
            break;
        };
        let close = open + 2 + rel_close;
        let inner = clean[open + 2..close].trim();
        if !inner.is_empty() {
            spans.push((open, close + 2, inner.to_string()));
        }
        cursor = close + 2;
    }

    if spans.is_empty() {
        return Vec::new();
    }

    let sib_group = make_sibling_group_id(note_id, sr_anchor, clean, "hl-cloze");
    let mut out = Vec::new();

    for (i, (_, _, target_ans)) in spans.iter().enumerate() {
        let cloze_idx = (i + 1) as u16;
        let mut front = String::new();
        let mut pos = 0usize;
        for (j, (s, e, ans)) in spans.iter().enumerate() {
            front.push_str(&clean[pos..*s]);
            if i == j {
                front.push_str("[...]");
            } else {
                front.push_str(ans);
            }
            pos = *e;
        }
        front.push_str(&clean[pos..]);

        out.push(ExtractedFlashcard {
            card_id: make_card_id(&sib_group, &format!("hl{cloze_idx}")),
            sibling_group_id: sib_group.clone(),
            source_note_id: note_id.to_string(),
            source_note_title: note_title.to_string(),
            heading_breadcrumb: breadcrumb.to_vec(),
            block_anchor: block_id.clone(),
            kind: FlashcardKind::ClozeDeletion {
                cloze_index: cloze_idx,
            },
            front_prompt: front,
            back_answer: target_ans.clone(),
            tags: tags.clone(),
            source_line,
        });
    }

    out
}

fn make_sibling_group_id(
    note_id: &str,
    explicit_anchor: Option<&str>,
    key_a: &str,
    key_b: &str,
) -> String {
    match explicit_anchor {
        Some(anc) if !anc.is_empty() => {
            format!("sgrp-{}", deterministic_digest_hex(&format!("{note_id}:{anc}"), 10))
        }
        _ => format!(
            "sgrp-{}",
            deterministic_digest_hex(&format!("{note_id}:{key_a}:{key_b}"), 10)
        ),
    }
}

fn make_card_id(sibling_group_id: &str, variant: &str) -> CardId {
    format!(
        "card-{}",
        deterministic_digest_hex(&format!("{sibling_group_id}:{variant}"), 12)
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::knowledge_ops::pkm::markdown_parser::parse_markdown_note;

    #[test]
    fn extracts_inline_bidirectional_multiline_and_cloze_sibling_cards() {
        let md = r#"---
title: Consensus Flashcards
tags: [systems/consensus]
---
# Quorum Rules
- What quorum size prevents split-brain in N-node Raft? :: Majority floor(N/2) + 1 ^q-quorum
- Linearizability ::: Strong real-time single-object ordering guarantee <!-- sr:lin-anchor -->
- Paxos Phase 1a message name
?
Prepare(n) broadcast by proposer to acceptors
- Raft safety requires {{c1::Leader Completeness::property}} and {{c2::Log Matching}} invariants.
- Highlight test: ==PreVote== prevents disruptive term inflation during partitions #cloze
"#;

        let note = parse_markdown_note("cards/consensus.md", md).unwrap();
        let extractor = FlashcardExtractor::default();
        let cards = extractor.extract_from_note("cards/consensus", &note);

        // 1 basic + 2 bidirectional + 1 multiline + 2 anki clozes + 1 highlight cloze = 7 cards
        assert_eq!(cards.len(), 7);

        // Bidirectional cards share sibling_group_id
        assert_eq!(cards[1].sibling_group_id, cards[2].sibling_group_id);
        assert_ne!(cards[1].card_id, cards[2].card_id);

        // Cloze c1 hides c1 with hint while revealing c2
        let c1 = cards
            .iter()
            .find(|c| c.kind == FlashcardKind::ClozeDeletion { cloze_index: 1 } && c.front_prompt.contains("[...:property]"))
            .expect("anki c1");
        assert!(c1.front_prompt.contains("Log Matching"));
        assert_eq!(c1.back_answer, "Leader Completeness");
    }
}
