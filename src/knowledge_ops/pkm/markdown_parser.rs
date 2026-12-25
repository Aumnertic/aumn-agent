//! Obsidian & Logseq Markdown AST Parser.
//!
//! Parses YAML frontmatter (`--- ... ---`), inline Dataview properties (`key:: value`),
//! `[[wikilinks]]` (including aliases `[[Target|Label]]`, heading refs `[[Target#Sec]]`,
//! block refs `[[Target#^blk]]`, and transclusions `![[Target#^blk]]`), hierarchical
//! `#nested/tags`, heading outlines, and `^block-id` anchors while ignoring fenced
//! and inline code spans.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{KnowledgeOpsError, KnowledgeOpsResult, TextSpan};

/// Parsed YAML frontmatter and inline Dataview metadata of a note.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct NoteFrontmatter {
    pub title: Option<String>,
    pub aliases: Vec<String>,
    pub tags: Vec<String>,
    pub status: Option<String>,
    pub note_type: Option<String>,
    pub created: Option<String>,
    pub updated: Option<String>,
    pub properties: BTreeMap<String, String>,
    pub inline_fields: BTreeMap<String, Vec<String>>,
}

/// Kind of outbound wiki reference extracted from Markdown body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum WikiLinkKind {
    StandardLink,
    HeadingLink,
    BlockRefLink,
    EmbedTransclusion,
}

/// Outbound `[[wikilink]]` or `![[embed]]` reference with exact location and target components.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundWikiLink {
    pub raw_syntax: String,
    pub target_note: String,
    pub heading_anchor: Option<String>,
    pub block_anchor: Option<String>,
    pub display_alias: Option<String>,
    pub kind: WikiLinkKind,
    pub line_number: usize,
    pub byte_span: TextSpan,
    pub context_excerpt: String,
}

/// Markdown heading node (`#` through `######`) inside a note outline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadingSection {
    pub level: u8,
    pub title: String,
    pub normalized_slug: String,
    pub line_number: usize,
    /// Byte span covering this heading line through the start of the next heading of `<= level`.
    pub section_span: TextSpan,
}

/// Addressable paragraph or list block carrying an Obsidian `^block-id` or Logseq `id::` anchor.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AddressableBlock {
    pub block_id: String,
    pub content: String,
    pub heading_breadcrumb: Vec<String>,
    pub line_number: usize,
    pub byte_span: TextSpan,
}

/// Fully parsed representation of one Obsidian/Logseq Markdown note.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedMarkdownNote {
    pub vault_rel_path: String,
    pub canonical_title: String,
    pub frontmatter: NoteFrontmatter,
    pub body_start_byte: usize,
    pub raw_markdown: String,
    pub headings: Vec<HeadingSection>,
    pub wikilinks: Vec<OutboundWikiLink>,
    /// Expanded tag set (`#ml/transformers` registers both `ml` and `ml/transformers`).
    pub expanded_tags: BTreeSet<String>,
    /// Leaf tags explicitly written in frontmatter or body.
    pub explicit_tags: BTreeSet<String>,
    pub blocks: BTreeMap<String, AddressableBlock>,
    pub word_count: usize,
}

/// Parses an Obsidian / Logseq Markdown file at `vault_rel_path`.
pub fn parse_markdown_note(
    vault_rel_path: &str,
    raw_markdown: &str,
) -> KnowledgeOpsResult<ParsedMarkdownNote> {
    let (mut frontmatter, body_start_byte) = extract_yaml_frontmatter(raw_markdown)?;
    let fallback_title = derive_title_from_path(vault_rel_path);

    let body = &raw_markdown[body_start_byte..];
    let code_mask = build_code_exclusion_mask(raw_markdown, body_start_byte);

    let mut headings = parse_headings(raw_markdown, body_start_byte, &code_mask);
    finalize_heading_section_spans(&mut headings, raw_markdown.len());

    let canonical_title = frontmatter
        .title
        .clone()
        .or_else(|| {
            headings
                .iter()
                .find(|h| h.level == 1)
                .map(|h| h.title.clone())
        })
        .unwrap_or(fallback_title);

    let mut explicit_tags: BTreeSet<String> = BTreeSet::new();
    for fm_tag in &frontmatter.tags {
        let clean = normalize_tag_name(fm_tag);
        if !clean.is_empty() {
            explicit_tags.insert(clean);
        }
    }

    let mut wikilinks = Vec::new();
    let mut blocks = BTreeMap::new();
    let mut heading_stack: Vec<(u8, String)> = Vec::new();

    let mut line_byte_offset = body_start_byte;
    let base_line_num = raw_markdown[..body_start_byte].matches('\n').count() + 1;

    for (rel_line_idx, raw_line) in body.split_inclusive('\n').enumerate() {
        let line_num = base_line_num + rel_line_idx;
        let line_trimmed = raw_line.trim_end_matches(['\r', '\n']);
        let line_end_byte = line_byte_offset + line_trimmed.len();

        let line_is_fenced = line_byte_offset < code_mask.len() && code_mask[line_byte_offset];
        if !line_is_fenced {
            // Maintain active heading breadcrumb
            if let Some((lvl, h_title)) = parse_atx_heading_line(line_trimmed) {
                while heading_stack.last().is_some_and(|(top_lvl, _)| *top_lvl >= lvl) {
                    heading_stack.pop();
                }
                heading_stack.push((lvl, h_title));
            }

            // Parse Logseq / Dataview inline `key:: value` properties
            extract_inline_dataview_fields(
                line_trimmed,
                line_byte_offset,
                &code_mask,
                &canonical_title,
                line_num,
                &heading_stack,
                &mut frontmatter.inline_fields,
                &mut blocks,
            );

            // Extract `[[wikilinks]]` and `![[transclusions]]`
            extract_line_wikilinks(
                raw_markdown,
                line_trimmed,
                line_byte_offset,
                line_num,
                &canonical_title,
                &code_mask,
                &mut wikilinks,
            );

            // Extract inline `#hierarchical/tags`
            extract_line_hashtags(
                line_trimmed,
                line_byte_offset,
                &code_mask,
                &mut explicit_tags,
            );

            // Extract trailing Obsidian `^block-id` anchor
            if let Some((blk_id, clean_content)) = extract_trailing_block_anchor(line_trimmed) {
                let breadcrumb = heading_stack.iter().map(|(_, t)| t.clone()).collect();
                blocks.insert(
                    blk_id.clone(),
                    AddressableBlock {
                        block_id: blk_id,
                        content: clean_content,
                        heading_breadcrumb: breadcrumb,
                        line_number: line_num,
                        byte_span: TextSpan::new(line_byte_offset, line_end_byte),
                    },
                );
            }
        }

        line_byte_offset += raw_line.len();
    }

    let mut expanded_tags = BTreeSet::new();
    for tag in &explicit_tags {
        for ancestor in expand_tag_hierarchy(tag) {
            expanded_tags.insert(ancestor);
        }
    }

    let word_count = body
        .split_whitespace()
        .filter(|w| w.chars().any(|c| c.is_alphanumeric()))
        .count();

    Ok(ParsedMarkdownNote {
        vault_rel_path: vault_rel_path.to_string(),
        canonical_title,
        frontmatter,
        body_start_byte,
        raw_markdown: raw_markdown.to_string(),
        headings,
        wikilinks,
        expanded_tags,
        explicit_tags,
        blocks,
        word_count,
    })
}

fn extract_yaml_frontmatter(raw: &str) -> KnowledgeOpsResult<(NoteFrontmatter, usize)> {
    let stripped_bom = raw.strip_prefix('\u{feff}').unwrap_or(raw);
    let bom_len = raw.len() - stripped_bom.len();

    let Some(after_open) = stripped_bom
        .strip_prefix("---\n")
        .or_else(|| stripped_bom.strip_prefix("---\r\n"))
    else {
        return Ok((NoteFrontmatter::default(), 0));
    };

    let open_len = stripped_bom.len() - after_open.len();
    let mut search_offset = 0usize;
    let mut yaml_end_rel = None;
    let mut body_start_rel = None;

    for line in after_open.split_inclusive('\n') {
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed == "---" || trimmed == "..." {
            yaml_end_rel = Some(search_offset);
            body_start_rel = Some(search_offset + line.len());
            break;
        }
        search_offset += line.len();
    }

    let (Some(y_end), Some(b_start)) = (yaml_end_rel, body_start_rel) else {
        return Ok((NoteFrontmatter::default(), 0));
    };

    let yaml_slice = &after_open[..y_end];
    let body_byte = bom_len + open_len + b_start;

    if yaml_slice.trim().is_empty() {
        return Ok((NoteFrontmatter::default(), body_byte));
    }

    let yaml_val: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(yaml_slice).map_err(|e| KnowledgeOpsError::Parse {
            context: "yaml_frontmatter",
            details: e.to_string(),
        })?;

    let mut fm = NoteFrontmatter::default();
    if let serde_yaml_ng::Value::Mapping(map) = yaml_val {
        for (k, v) in map {
            let Some(key_str) = k.as_str() else {
                continue;
            };
            let key_lower = key_str.trim().to_lowercase();
            match key_lower.as_str() {
                "title" => fm.title = yaml_scalar_to_string(&v),
                "alias" | "aliases" => fm.aliases.extend(yaml_value_to_string_list(&v)),
                "tag" | "tags" => fm.tags.extend(yaml_value_to_string_list(&v)),
                "status" => fm.status = yaml_scalar_to_string(&v),
                "type" | "category" | "kind" => fm.note_type = yaml_scalar_to_string(&v),
                "created" | "date" => fm.created = yaml_scalar_to_string(&v),
                "updated" | "modified" => fm.updated = yaml_scalar_to_string(&v),
                _ => {
                    if let Some(s) = yaml_scalar_to_string(&v) {
                        fm.properties.insert(key_str.to_string(), s);
                    }
                }
            }
        }
    }

    Ok((fm, body_byte))
}

fn yaml_scalar_to_string(v: &serde_yaml_ng::Value) -> Option<String> {
    match v {
        serde_yaml_ng::Value::String(s) => Some(s.trim().to_string()),
        serde_yaml_ng::Value::Number(n) => Some(n.to_string()),
        serde_yaml_ng::Value::Bool(b) => Some(b.to_string()),
        _ => None,
    }
}

fn yaml_value_to_string_list(v: &serde_yaml_ng::Value) -> Vec<String> {
    match v {
        serde_yaml_ng::Value::Sequence(seq) => {
            seq.iter().filter_map(yaml_scalar_to_string).collect()
        }
        serde_yaml_ng::Value::String(s) => s
            .split([',', ' '])
            .map(str::trim)
            .filter(|p| !p.is_empty())
            .map(ToOwned::to_owned)
            .collect(),
        _ => Vec::new(),
    }
}

/// Builds a byte-level boolean mask where `true` means the byte lies inside a fenced code block
/// (` ``` ` or `~~~`) or an inline backtick span (`` `...` ``).
fn build_code_exclusion_mask(raw: &str, start_byte: usize) -> Vec<bool> {
    let mut mask = vec![false; raw.len()];
    let mut in_fence: Option<char> = None;
    let mut offset = start_byte;

    for line in raw[start_byte..].split_inclusive('\n') {
        let trimmed = line.trim_start();
        let fence_char = if trimmed.starts_with("```") {
            Some('`')
        } else if trimmed.starts_with("~~~") {
            Some('~')
        } else {
            None
        };

        if let Some(fc) = fence_char {
            for b in &mut mask[offset..offset + line.len()] {
                *b = true;
            }
            match in_fence {
                None => in_fence = Some(fc),
                Some(active) if active == fc => in_fence = None,
                Some(_) => {}
            }
            offset += line.len();
            continue;
        }

        if in_fence.is_some() {
            for b in &mut mask[offset..offset + line.len()] {
                *b = true;
            }
            offset += line.len();
            continue;
        }

        // Mark inline `...` code spans on this line
        let bytes = line.as_bytes();
        let mut i = 0usize;
        while i < bytes.len() {
            if bytes[i] == b'`' {
                let mut ticks = 1usize;
                while i + ticks < bytes.len() && bytes[i + ticks] == b'`' {
                    ticks += 1;
                }
                // Find matching closing run of `ticks` backticks on the same line
                let mut j = i + ticks;
                let mut closed = None;
                while j < bytes.len() {
                    if bytes[j] == b'`' {
                        let mut close_ticks = 1usize;
                        while j + close_ticks < bytes.len() && bytes[j + close_ticks] == b'`' {
                            close_ticks += 1;
                        }
                        if close_ticks == ticks {
                            closed = Some(j + close_ticks);
                            break;
                        }
                        j += close_ticks;
                    } else {
                        j += 1;
                    }
                }
                if let Some(end_inline) = closed {
                    for b in &mut mask[offset + i..offset + end_inline] {
                        *b = true;
                    }
                    i = end_inline;
                    continue;
                }
                i += ticks;
            } else {
                i += 1;
            }
        }

        offset += line.len();
    }

    mask
}

fn parse_headings(raw: &str, body_start: usize, code_mask: &[bool]) -> Vec<HeadingSection> {
    let mut headings = Vec::new();
    let mut offset = body_start;
    let base_line = raw[..body_start].matches('\n').count() + 1;

    for (idx, line) in raw[body_start..].split_inclusive('\n').enumerate() {
        if offset < code_mask.len() && code_mask[offset] {
            offset += line.len();
            continue;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if let Some((level, title)) = parse_atx_heading_line(trimmed) {
            headings.push(HeadingSection {
                level,
                normalized_slug: slugify_heading(&title),
                title,
                line_number: base_line + idx,
                section_span: TextSpan::new(offset, offset + line.len()),
            });
        }
        offset += line.len();
    }
    headings
}

fn finalize_heading_section_spans(headings: &mut [HeadingSection], doc_len: usize) {
    for i in 0..headings.len() {
        let cur_lvl = headings[i].level;
        let start = headings[i].section_span.start_byte;
        let end = headings[i + 1..]
            .iter()
            .find(|h| h.level <= cur_lvl)
            .map(|h| h.section_span.start_byte)
            .unwrap_or(doc_len);
        headings[i].section_span = TextSpan::new(start, end);
    }
}

fn parse_atx_heading_line(line: &str) -> Option<(u8, String)> {
    let trimmed = line.trim_start();
    let hashes = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &trimmed[hashes..];
    if !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let title = after
        .trim()
        .trim_end_matches('#')
        .trim();
    if title.is_empty() {
        None
    } else {
        Some((hashes as u8, title.to_string()))
    }
}

#[allow(clippy::too_many_arguments)]
fn extract_inline_dataview_fields(
    line: &str,
    line_byte_offset: usize,
    code_mask: &[bool],
    _note_title: &str,
    line_num: usize,
    heading_stack: &[(u8, String)],
    inline_fields: &mut BTreeMap<String, Vec<String>>,
    blocks: &mut BTreeMap<String, AddressableBlock>,
) {
    // Skip flashcard lines using spaced ` :: ` separator with long question phrases (> 4 words before `::`)
    let Some(pos) = line.find("::") else {
        return;
    };
    if line_byte_offset + pos < code_mask.len() && code_mask[line_byte_offset + pos] {
        return;
    }
    // Ignore `:::` bidirectional flashcard operator
    if line[pos..].starts_with(":::") {
        return;
    }

    let left = line[..pos]
        .trim_start_matches(['-', '*', ' ', '\t'])
        .trim();
    let right = line[pos + 2..].trim();
    if left.is_empty() || right.is_empty() {
        return;
    }

    // Valid Dataview / Logseq property key: 1-2 identifier words without `?` or spaces > 1
    let valid_key = left.len() <= 36
        && !left.contains('?')
        && left.split_whitespace().count() <= 2
        && left
            .chars()
            .all(|c| c.is_alphanumeric() || matches!(c, '_' | '-' | ' '));

    if !valid_key {
        return;
    }

    let norm_key = left.to_lowercase().replace(' ', "_");
    if norm_key == "id" {
        let breadcrumb = heading_stack.iter().map(|(_, t)| t.clone()).collect();
        blocks.insert(
            right.to_string(),
            AddressableBlock {
                block_id: right.to_string(),
                content: right.to_string(),
                heading_breadcrumb: breadcrumb,
                line_number: line_num,
                byte_span: TextSpan::new(line_byte_offset, line_byte_offset + line.len()),
            },
        );
    }
    inline_fields
        .entry(norm_key)
        .or_default()
        .push(right.to_string());
}

fn extract_line_wikilinks(
    _full_doc: &str,
    line: &str,
    line_byte_offset: usize,
    line_num: usize,
    self_note_title: &str,
    code_mask: &[bool],
    out: &mut Vec<OutboundWikiLink>,
) {
    let bytes = line.as_bytes();
    let mut i = 0usize;

    while i + 3 < bytes.len() {
        let abs_pos = line_byte_offset + i;
        if abs_pos < code_mask.len() && code_mask[abs_pos] {
            i += 1;
            continue;
        }

        let is_embed = bytes[i] == b'!' && i + 2 < bytes.len() && bytes[i + 1] == b'[' && bytes[i + 2] == b'[';
        let is_link = bytes[i] == b'[' && bytes[i + 1] == b'[';

        if !is_embed && !is_link {
            i += 1;
            continue;
        }

        let open_start = i;
        let inner_start = if is_embed { i + 3 } else { i + 2 };
        let mut close_pos = None;
        let mut j = inner_start;
        while j + 1 < bytes.len() {
            if bytes[j] == b']' && bytes[j + 1] == b']' {
                close_pos = Some(j);
                break;
            }
            j += 1;
        }

        let Some(inner_end) = close_pos else {
            i = inner_start;
            continue;
        };

        let raw_end = inner_end + 2;
        let inner = line[inner_start..inner_end].trim();
        if !inner.is_empty() {
            let link = parse_wikilink_inner(
                &line[open_start..raw_end],
                inner,
                is_embed,
                self_note_title,
                line_num,
                TextSpan::new(line_byte_offset + open_start, line_byte_offset + raw_end),
                line.trim(),
            );
            out.push(link);
        }
        i = raw_end;
    }
}

fn parse_wikilink_inner(
    raw_syntax: &str,
    inner: &str,
    is_embed: bool,
    self_note_title: &str,
    line_number: usize,
    byte_span: TextSpan,
    context_line: &str,
) -> OutboundWikiLink {
    let (target_and_anchor, display_alias) = match inner.split_once('|') {
        Some((lhs, rhs)) => (lhs.trim(), Some(rhs.trim().to_string())),
        None => (inner, None),
    };

    let (raw_note, anchor_part) = match target_and_anchor.split_once('#') {
        Some((n, a)) => (n.trim(), Some(a.trim())),
        None => (target_and_anchor.trim(), None),
    };

    let target_note = if raw_note.is_empty() {
        self_note_title.to_string()
    } else {
        raw_note
            .strip_suffix(".md")
            .unwrap_or(raw_note)
            .trim()
            .to_string()
    };

    let (heading_anchor, block_anchor, mut kind) = match anchor_part {
        Some(anc) if anc.starts_with('^') => (
            None,
            Some(anc.trim_start_matches('^').to_string()),
            WikiLinkKind::BlockRefLink,
        ),
        Some(anc) if !anc.is_empty() => (
            Some(anc.to_string()),
            None,
            WikiLinkKind::HeadingLink,
        ),
        _ => (None, None, WikiLinkKind::StandardLink),
    };

    if is_embed {
        kind = WikiLinkKind::EmbedTransclusion;
    }

    OutboundWikiLink {
        raw_syntax: raw_syntax.to_string(),
        target_note,
        heading_anchor,
        block_anchor,
        display_alias,
        kind,
        line_number,
        byte_span,
        context_excerpt: context_line.to_string(),
    }
}

fn extract_line_hashtags(
    line: &str,
    line_byte_offset: usize,
    code_mask: &[bool],
    explicit_tags: &mut BTreeSet<String>,
) {
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut idx = 0usize;

    while idx < chars.len() {
        let (b_off, ch) = chars[idx];
        let abs = line_byte_offset + b_off;
        if ch != '#' || (abs < code_mask.len() && code_mask[abs]) {
            idx += 1;
            continue;
        }

        // Must be at start of line or preceded by whitespace / '(' / '['
        let valid_boundary = idx == 0 || {
            let prev = chars[idx - 1].1;
            prev.is_whitespace() || matches!(prev, '(' | '[')
        };
        if !valid_boundary {
            idx += 1;
            continue;
        }

        let mut end_idx = idx + 1;
        while end_idx < chars.len() {
            let c = chars[end_idx].1;
            if c.is_alphanumeric() || matches!(c, '_' | '-' | '/') {
                end_idx += 1;
            } else {
                break;
            }
        }

        if end_idx > idx + 1 {
            let start_b = chars[idx + 1].0;
            let end_b = if end_idx < chars.len() {
                chars[end_idx].0
            } else {
                line.len()
            };
            let candidate = line[start_b..end_b].trim_matches('/');
            if is_valid_obsidian_tag(candidate) {
                explicit_tags.insert(normalize_tag_name(candidate));
            }
        }
        idx = end_idx;
    }
}

fn is_valid_obsidian_tag(candidate: &str) -> bool {
    if candidate.is_empty() {
        return false;
    }
    // Purely numeric `#123` is an issue number, not an Obsidian tag
    if candidate.chars().all(|c| c.is_ascii_digit()) {
        return false;
    }
    // Reject 6-char or 3-char pure hex color codes like `#ff00aa` when lowercase/hex-only without letters > f?
    // Wait: words like `#facade` or `#coffee` are real English words; only reject `#00ff00` when starts with digit!
    if candidate.chars().next().is_some_and(|c| c.is_ascii_digit())
        && !candidate.contains('/')
        && !candidate.contains('-')
        && !candidate.contains('_')
    {
        return false;
    }
    true
}

fn extract_trailing_block_anchor(line: &str) -> Option<(String, String)> {
    let trimmed = line.trim_end();
    let caret_pos = trimmed.rfind(" ^")?;
    let id_part = &trimmed[caret_pos + 2..];
    if id_part.is_empty()
        || !id_part
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    {
        return None;
    }
    let clean_content = trimmed[..caret_pos]
        .trim_start_matches(['-', '*', ' '])
        .trim()
        .to_string();
    Some((id_part.to_string(), clean_content))
}

pub fn normalize_tag_name(raw: &str) -> String {
    raw.trim()
        .trim_start_matches('#')
        .trim_matches('/')
        .to_lowercase()
}

pub fn expand_tag_hierarchy(tag: &str) -> Vec<String> {
    let norm = normalize_tag_name(tag);
    if norm.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut prefix = String::new();
    for seg in norm.split('/') {
        if seg.is_empty() {
            continue;
        }
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(seg);
        out.push(prefix.clone());
    }
    out
}

pub fn slugify_heading(title: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in title.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
}

pub fn derive_title_from_path(vault_rel_path: &str) -> String {
    let file_name = vault_rel_path
        .rsplit('/')
        .next()
        .unwrap_or(vault_rel_path);
    file_name
        .strip_suffix(".md")
        .unwrap_or(file_name)
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_frontmatter_wikilinks_tags_blocks_and_skips_code_spans() {
        let md = r##"---
title: Distributed Consensus Notes
aliases: [Consensus, SMR]
tags:
  - systems/distributed
status: evergreen
---
# Raft Architecture
topic:: consensus-protocols

Raft relies on [[Leader Election|term-based elections]] and ![[Log Replication#^rep-inv]] for safety #systems/raft/safety.
Inline code `[[IgnoredCodeLink]] #ignored_tag` must not be indexed.

```rust
// Fenced [[IgnoredFenceLink]] and #ignored_fence_tag
let x = "#00ff00";
```

Leader completeness guarantees committed entries survive elections. ^leader-comp
"##;

        let parsed = parse_markdown_note("systems/raft.md", md).expect("parse markdown");
        assert_eq!(parsed.canonical_title, "Distributed Consensus Notes");
        assert_eq!(parsed.frontmatter.aliases, vec!["Consensus", "SMR"]);
        assert_eq!(
            parsed.frontmatter.inline_fields.get("topic").cloned(),
            Some(vec!["consensus-protocols".to_string()])
        );

        assert_eq!(parsed.wikilinks.len(), 2);
        assert_eq!(parsed.wikilinks[0].target_note, "Leader Election");
        assert_eq!(
            parsed.wikilinks[0].display_alias.as_deref(),
            Some("term-based elections")
        );
        assert_eq!(parsed.wikilinks[1].target_note, "Log Replication");
        assert_eq!(parsed.wikilinks[1].block_anchor.as_deref(), Some("rep-inv"));
        assert_eq!(parsed.wikilinks[1].kind, WikiLinkKind::EmbedTransclusion);

        assert!(parsed.expanded_tags.contains("systems"));
        assert!(parsed.expanded_tags.contains("systems/distributed"));
        assert!(parsed.expanded_tags.contains("systems/raft"));
        assert!(parsed.expanded_tags.contains("systems/raft/safety"));
        assert!(!parsed.expanded_tags.contains("ignored_tag"));
        assert!(!parsed.expanded_tags.contains("ignored_fence_tag"));

        let blk = parsed.blocks.get("leader-comp").expect("block anchor");
        assert!(blk.content.contains("Leader completeness"));
    }
}
