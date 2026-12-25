use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::code_intel::extract_file_outline;
use crate::code_intel::patch::myers::{EditOp, myers_diff_lines};
use crate::code_intel::types::{FileOutline, Language};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ConflictCategory {
    ImportBlockDivergence,
    ParallelSymbolAdditions,
    OverlappingSymbolEdit { symbol_qualified_name: String },
    DeleteModifyConflict { deleted_in_ours: bool },
    GeneralTextConflict,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConflictRegion {
    pub base_range_1: (usize, usize),
    pub base_lines: Vec<String>,
    pub ours_lines: Vec<String>,
    pub theirs_lines: Vec<String>,
    pub category: ConflictCategory,
    pub suggested_resolution: Option<Vec<String>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum MergeChunk {
    Resolved(Vec<String>),
    Conflict(MergeConflictRegion),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ThreeWayMergeOutcome {
    pub merged_text: String,
    pub has_conflicts: bool,
    pub conflict_count: usize,
    pub auto_resolved_imports: usize,
    pub chunks: Vec<MergeChunk>,
}

#[derive(Debug, Clone, Copy)]
pub struct ThreeWayMergeConfig {
    pub auto_resolve_additive_imports: bool,
    pub include_diff3_base_markers: bool,
    pub ours_label: &'static str,
    pub theirs_label: &'static str,
}

impl Default for ThreeWayMergeConfig {
    fn default() -> Self {
        Self {
            auto_resolve_additive_imports: true,
            include_diff3_base_markers: true,
            ours_label: "OURS",
            theirs_label: "THEIRS",
        }
    }
}

/// Pure-Rust `diff3` 3-way merge engine with outline-aware conflict classification and additive import merging.
#[derive(Debug, Clone, Default)]
pub struct ThreeWayMerger {
    config: ThreeWayMergeConfig,
}

impl ThreeWayMerger {
    pub fn new(config: ThreeWayMergeConfig) -> Self {
        Self { config }
    }

    pub fn merge_files(
        &self,
        file_path: &str,
        base_text: &str,
        ours_text: &str,
        theirs_text: &str,
    ) -> ThreeWayMergeOutcome {
        let base_lines = split_lines(base_text);
        let ours_lines = split_lines(ours_text);
        let theirs_lines = split_lines(theirs_text);

        let edits_ours = extract_hunk_edits(&base_lines, &ours_lines);
        let edits_theirs = extract_hunk_edits(&base_lines, &theirs_lines);

        let base_outline = extract_file_outline(file_path, base_text);

        let mut chunks: Vec<MergeChunk> = Vec::new();
        let mut base_pos = 0usize;
        let mut oi = 0usize;
        let mut ti = 0usize;
        let mut conflict_count = 0usize;
        let mut auto_resolved_imports = 0usize;

        while oi < edits_ours.len() || ti < edits_theirs.len() {
            // Pick the earliest starting edit across ours and theirs.
            let next_o = edits_ours.get(oi);
            let next_t = edits_theirs.get(ti);

            let take_ours_only = match (next_o, next_t) {
                (Some(o), Some(t)) => o.base_end < t.base_start || (o.base_end == t.base_start && o.base_start < o.base_end),
                (Some(_), None) => true,
                (None, _) => false,
            };
            let take_theirs_only = match (next_o, next_t) {
                (Some(o), Some(t)) => t.base_end < o.base_start || (t.base_end == o.base_start && t.base_start < t.base_end),
                (None, Some(_)) => true,
                (_, None) => false,
            };

            if take_ours_only {
                let o = &edits_ours[oi];
                if base_pos < o.base_start {
                    push_resolved(&mut chunks, &base_lines[base_pos..o.base_start]);
                }
                push_resolved(&mut chunks, &o.replacement);
                base_pos = o.base_end;
                oi += 1;
                continue;
            }

            if take_theirs_only {
                let t = &edits_theirs[ti];
                if base_pos < t.base_start {
                    push_resolved(&mut chunks, &base_lines[base_pos..t.base_start]);
                }
                push_resolved(&mut chunks, &t.replacement);
                base_pos = t.base_end;
                ti += 1;
                continue;
            }

            // Overlapping or adjacent edits between `ours` and `theirs`: expand transitive overlap cluster!
            let mut region_start = usize::MAX;
            let mut region_end = 0usize;
            if let Some(o) = next_o {
                region_start = region_start.min(o.base_start);
                region_end = region_end.max(o.base_end);
            }
            if let Some(t) = next_t {
                region_start = region_start.min(t.base_start);
                region_end = region_end.max(t.base_end);
            }

            let o_start_idx = oi;
            let t_start_idx = ti;
            loop {
                let mut grew = false;
                while let Some(o) = edits_ours.get(oi) {
                    if o.base_start < region_end || (o.base_start == region_end && oi == o_start_idx) {
                        region_end = region_end.max(o.base_end);
                        oi += 1;
                        grew = true;
                    } else {
                        break;
                    }
                }
                while let Some(t) = edits_theirs.get(ti) {
                    if t.base_start < region_end || (t.base_start == region_end && ti == t_start_idx) {
                        region_end = region_end.max(t.base_end);
                        ti += 1;
                        grew = true;
                    } else {
                        break;
                    }
                }
                if !grew {
                    break;
                }
            }

            if base_pos < region_start {
                push_resolved(&mut chunks, &base_lines[base_pos..region_start]);
            }

            let base_slice = base_lines[region_start..region_end].to_vec();
            let ours_slice = materialize_region(
                &base_lines,
                region_start,
                region_end,
                &edits_ours[o_start_idx..oi],
            );
            let theirs_slice = materialize_region(
                &base_lines,
                region_start,
                region_end,
                &edits_theirs[t_start_idx..ti],
            );
            base_pos = region_end;

            // Identical modification on both branches -> clean convergence!
            if ours_slice == theirs_slice {
                push_resolved(&mut chunks, &ours_slice);
                continue;
            }

            let category = classify_conflict_region(
                base_outline.language,
                &base_outline,
                (region_start + 1, region_end.max(region_start + 1)),
                &base_slice,
                &ours_slice,
                &theirs_slice,
            );

            let suggested = try_suggest_import_union(
                base_outline.language,
                &category,
                &base_slice,
                &ours_slice,
                &theirs_slice,
            );

            if self.config.auto_resolve_additive_imports
                && let Some(merged_imports) = &suggested
            {
                auto_resolved_imports += 1;
                push_resolved(&mut chunks, merged_imports);
                continue;
            }

            conflict_count += 1;
            chunks.push(MergeChunk::Conflict(MergeConflictRegion {
                base_range_1: (region_start + 1, region_end.max(region_start + 1)),
                base_lines: base_slice,
                ours_lines: ours_slice,
                theirs_lines: theirs_slice,
                category,
                suggested_resolution: suggested,
            }));
        }

        if base_pos < base_lines.len() {
            push_resolved(&mut chunks, &base_lines[base_pos..]);
        }

        let merged_text = self.render_merged_chunks(&chunks, base_text.ends_with('\n') || ours_text.ends_with('\n'));
        ThreeWayMergeOutcome {
            merged_text,
            has_conflicts: conflict_count > 0,
            conflict_count,
            auto_resolved_imports,
            chunks,
        }
    }

    fn render_merged_chunks(&self, chunks: &[MergeChunk], trailing_newline: bool) -> String {
        let mut out_lines: Vec<String> = Vec::new();
        for chunk in chunks {
            match chunk {
                MergeChunk::Resolved(lines) => out_lines.extend(lines.iter().cloned()),
                MergeChunk::Conflict(c) => {
                    out_lines.push(format!("<<<<<<< {}", self.config.ours_label));
                    out_lines.extend(c.ours_lines.iter().cloned());
                    if self.config.include_diff3_base_markers {
                        out_lines.push("||||||| BASE".to_string());
                        out_lines.extend(c.base_lines.iter().cloned());
                    }
                    out_lines.push("=======".to_string());
                    out_lines.extend(c.theirs_lines.iter().cloned());
                    out_lines.push(format!(">>>>>>> {}", self.config.theirs_label));
                }
            }
        }
        if out_lines.is_empty() {
            return String::new();
        }
        let mut text = out_lines.join("\n");
        if trailing_newline {
            text.push('\n');
        }
        text
    }
}

#[derive(Debug, Clone)]
struct BaseEdit {
    base_start: usize,
    base_end: usize,
    replacement: Vec<String>,
}

fn extract_hunk_edits(base: &[String], side: &[String]) -> Vec<BaseEdit> {
    let ops = myers_diff_lines(base, side);
    let mut edits: Vec<BaseEdit> = Vec::new();
    let mut cur_base_pos = 0usize;
    let mut active_start: Option<usize> = None;
    let mut active_rep: Vec<String> = Vec::new();

    for op in ops {
        match op {
            EditOp::Equal(bi, _) => {
                if let Some(s) = active_start.take() {
                    edits.push(BaseEdit {
                        base_start: s,
                        base_end: cur_base_pos,
                        replacement: std::mem::take(&mut active_rep),
                    });
                }
                cur_base_pos = bi + 1;
            }
            EditOp::Delete(bi) => {
                if active_start.is_none() {
                    active_start = Some(bi);
                }
                cur_base_pos = bi + 1;
            }
            EditOp::Insert(si) => {
                if active_start.is_none() {
                    active_start = Some(cur_base_pos);
                }
                active_rep.push(side[si].clone());
            }
        }
    }

    if let Some(s) = active_start {
        edits.push(BaseEdit {
            base_start: s,
            base_end: cur_base_pos,
            replacement: active_rep,
        });
    }
    edits
}

fn materialize_region(
    base: &[String],
    region_start: usize,
    region_end: usize,
    edits: &[BaseEdit],
) -> Vec<String> {
    let mut out = Vec::new();
    let mut cursor = region_start;
    for e in edits {
        if cursor < e.base_start {
            out.extend(base[cursor..e.base_start].iter().cloned());
        }
        out.extend(e.replacement.iter().cloned());
        cursor = e.base_end;
    }
    if cursor < region_end {
        out.extend(base[cursor..region_end].iter().cloned());
    }
    out
}

fn push_resolved(chunks: &mut Vec<MergeChunk>, lines: &[String]) {
    if lines.is_empty() {
        return;
    }
    if let Some(MergeChunk::Resolved(prev)) = chunks.last_mut() {
        prev.extend(lines.iter().cloned());
    } else {
        chunks.push(MergeChunk::Resolved(lines.to_vec()));
    }
}

fn classify_conflict_region(
    language: Language,
    base_outline: &FileOutline,
    base_range_1: (usize, usize),
    base_slice: &[String],
    ours_slice: &[String],
    theirs_slice: &[String],
) -> ConflictCategory {
    let all_import_lines = [base_slice, ours_slice, theirs_slice]
        .into_iter()
        .flatten()
        .all(|l| l.trim().is_empty() || is_single_line_import(language, l));

    if all_import_lines && (!ours_slice.is_empty() || !theirs_slice.is_empty()) {
        return ConflictCategory::ImportBlockDivergence;
    }

    if !base_slice.is_empty() && ours_slice.iter().all(|l| l.trim().is_empty()) {
        return ConflictCategory::DeleteModifyConflict {
            deleted_in_ours: true,
        };
    }
    if !base_slice.is_empty() && theirs_slice.iter().all(|l| l.trim().is_empty()) {
        return ConflictCategory::DeleteModifyConflict {
            deleted_in_ours: false,
        };
    }

    if base_slice.is_empty() && !ours_slice.is_empty() && !theirs_slice.is_empty() {
        return ConflictCategory::ParallelSymbolAdditions;
    }

    // Find the innermost enclosing symbol in `base_outline` overlapping `base_range_1`.
    let enclosing = base_outline
        .definitions
        .iter()
        .filter(|d| d.span.start.line <= base_range_1.1 && base_range_1.0 <= d.span.end.line)
        .min_by_key(|d| d.span.line_span_len());

    if let Some(sym) = enclosing {
        return ConflictCategory::OverlappingSymbolEdit {
            symbol_qualified_name: sym.qualified_name.clone(),
        };
    }

    ConflictCategory::GeneralTextConflict
}

fn try_suggest_import_union(
    language: Language,
    category: &ConflictCategory,
    base_slice: &[String],
    ours_slice: &[String],
    theirs_slice: &[String],
) -> Option<Vec<String>> {
    if *category != ConflictCategory::ImportBlockDivergence {
        return None;
    }
    // Only auto-merge when neither side deleted an existing base import line (purely additive).
    let ours_set: BTreeSet<&str> = ours_slice
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();
    let theirs_set: BTreeSet<&str> = theirs_slice
        .iter()
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .collect();

    for b in base_slice.iter().map(|s| s.trim()).filter(|s| !s.is_empty()) {
        if !ours_set.contains(b) || !theirs_set.contains(b) {
            return None;
        }
        if !is_single_line_import(language, b) {
            return None;
        }
    }

    let mut combined: Vec<String> = Vec::new();
    let mut seen = BTreeSet::new();
    for line in ours_slice.iter().chain(theirs_slice.iter()) {
        let key = line.trim();
        if key.is_empty() {
            continue;
        }
        if seen.insert(key.to_string()) {
            combined.push(line.clone());
        }
    }
    combined.sort();
    Some(combined)
}

fn is_single_line_import(language: Language, line: &str) -> bool {
    let t = line.trim();
    match language {
        Language::Rust => {
            (t.starts_with("use ") || t.starts_with("pub use "))
                && t.ends_with(';')
                && !t.contains('{')
        }
        Language::Python => {
            (t.starts_with("import ") || t.starts_with("from ")) && !t.contains('(')
        }
        Language::TypeScript | Language::JavaScript => {
            t.starts_with("import ") && t.contains(" from ") && (t.ends_with(';') || t.ends_with('\'') || t.ends_with('"'))
        }
        Language::Java => t.starts_with("import ") && t.ends_with(';'),
        Language::C | Language::Cpp => t.starts_with("#include "),
        _ => false,
    }
}

fn split_lines(text: &str) -> Vec<String> {
    if text.is_empty() {
        return Vec::new();
    }
    let stripped = text.strip_suffix('\n').unwrap_or(text);
    stripped
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l).to_string())
        .collect()
}
