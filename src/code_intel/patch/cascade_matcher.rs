use crate::code_intel::patch::myers::block_similarity;
use crate::code_intel::patch::types::{
    CascadeConfig, MatchLevel, MatchResolution, PatchFailureReason, SearchReplaceBlock,
};

/// 4-level cascade matcher (`Exact` -> `LineTrimmed` -> `IndentNormalized` -> `FuzzyMyers`)
/// with indentation re-projection and strict ambiguity rejection.
#[derive(Debug, Clone, Default)]
pub struct CascadeMatcher {
    config: CascadeConfig,
}

impl CascadeMatcher {
    pub fn new(config: CascadeConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &CascadeConfig {
        &self.config
    }

    pub fn resolve_block(
        &self,
        file_path: &str,
        block_index: usize,
        buffer_lines: &[String],
        block: &SearchReplaceBlock,
    ) -> Result<MatchResolution, PatchFailureReason> {
        let needle = &block.search_lines;
        if needle.is_empty() {
            let insert_at = block
                .line_hint
                .map(|h| h.saturating_sub(1).min(buffer_lines.len()))
                .unwrap_or(buffer_lines.len());
            return Ok(MatchResolution {
                start_line_0: insert_at,
                end_line_0: insert_at,
                level: MatchLevel::Exact,
                similarity: 1.0,
                projected_replacement: block.replace_lines.clone(),
            });
        }

        if needle.len() > buffer_lines.len() {
            return Err(self.no_match_err(file_path, block_index, needle, 0.0, None));
        }

        // Level 1: Exact line-by-line match.
        let exact_hits = find_window_matches(buffer_lines, needle, |a, b| a == b);
        if let Some(res) = self.disambiguate_deterministic(
            file_path,
            block_index,
            MatchLevel::Exact,
            &exact_hits,
            needle.len(),
            block.line_hint,
            false,
            buffer_lines,
            block,
        )? {
            return Ok(res);
        }

        // Level 2: Trailing-whitespace trimmed match, then full line-trimmed match.
        let rtrim_hits = find_window_matches(buffer_lines, needle, |a, b| {
            a.trim_end() == b.trim_end()
        });
        if let Some(res) = self.disambiguate_deterministic(
            file_path,
            block_index,
            MatchLevel::LineTrimmed,
            &rtrim_hits,
            needle.len(),
            block.line_hint,
            false,
            buffer_lines,
            block,
        )? {
            return Ok(res);
        }

        // Level 3: Relative-indentation normalized match (preserves internal nesting structure!).
        let (needle_base_indent, needle_rel) = strip_min_indent(needle);
        let indent_hits = find_indent_normalized_matches(buffer_lines, &needle_rel);
        if let Some(res) = self.disambiguate_deterministic(
            file_path,
            block_index,
            MatchLevel::IndentNormalized,
            &indent_hits,
            needle.len(),
            block.line_hint,
            true,
            buffer_lines,
            block,
        )? {
            let _ = needle_base_indent;
            return Ok(res);
        }

        // Fallback within Level 2/3: per-line full trim (`a.trim() == b.trim()`) with indent projection.
        let full_trim_hits = find_window_matches(buffer_lines, needle, |a, b| a.trim() == b.trim());
        if let Some(res) = self.disambiguate_deterministic(
            file_path,
            block_index,
            MatchLevel::LineTrimmed,
            &full_trim_hits,
            needle.len(),
            block.line_hint,
            true,
            buffer_lines,
            block,
        )? {
            return Ok(res);
        }

        // Level 4: Myers/Levenshtein sliding-window fuzzy match with ambiguity margin rejection.
        if !self.config.enable_fuzzy {
            return Err(self.no_match_err(file_path, block_index, needle, 0.0, None));
        }
        self.resolve_fuzzy(file_path, block_index, buffer_lines, block)
    }

    #[allow(clippy::too_many_arguments)]
    fn disambiguate_deterministic(
        &self,
        file_path: &str,
        block_index: usize,
        level: MatchLevel,
        hits: &[usize],
        win_len: usize,
        line_hint: Option<usize>,
        reproject_indent: bool,
        buffer_lines: &[String],
        block: &SearchReplaceBlock,
    ) -> Result<Option<MatchResolution>, PatchFailureReason> {
        if hits.is_empty() {
            return Ok(None);
        }
        let chosen = if hits.len() == 1 {
            hits[0]
        } else if let Some(hint_1) = line_hint {
            let hint_0 = hint_1.saturating_sub(1);
            let mut by_dist: Vec<(usize, usize)> = hits
                .iter()
                .map(|&h| (h.abs_diff(hint_0), h))
                .collect();
            by_dist.sort_unstable_by_key(|(d, _)| *d);
            let (best_dist, best_pos) = by_dist[0];
            let second_dist = by_dist[1].0;
            if best_dist <= self.config.hint_disambiguation_radius
                && second_dist > best_dist + self.config.hint_disambiguation_radius
            {
                best_pos
            } else {
                return Err(PatchFailureReason::AmbiguousMatch {
                    path: file_path.to_string(),
                    block_index,
                    level,
                    candidate_lines_1: hits.iter().map(|h| h + 1).collect(),
                    top_scores: vec![1.0; hits.len().min(4)],
                });
            }
        } else {
            return Err(PatchFailureReason::AmbiguousMatch {
                path: file_path.to_string(),
                block_index,
                level,
                candidate_lines_1: hits.iter().map(|h| h + 1).collect(),
                top_scores: vec![1.0; hits.len().min(4)],
            });
        };

        let projected_replacement = if reproject_indent {
            project_replacement_indentation(
                &block.search_lines,
                &buffer_lines[chosen..chosen + win_len],
                &block.replace_lines,
            )
        } else {
            block.replace_lines.clone()
        };

        Ok(Some(MatchResolution {
            start_line_0: chosen,
            end_line_0: chosen + win_len,
            level,
            similarity: 1.0,
            projected_replacement,
        }))
    }

    fn resolve_fuzzy(
        &self,
        file_path: &str,
        block_index: usize,
        buffer_lines: &[String],
        block: &SearchReplaceBlock,
    ) -> Result<MatchResolution, PatchFailureReason> {
        let needle = &block.search_lines;
        let n_len = needle.len();
        let buf_len = buffer_lines.len();

        let (scan_start, scan_end) = if let Some(hint_1) = block.line_hint {
            if buf_len > self.config.max_unhinted_fuzzy_lines {
                let center = hint_1.saturating_sub(1);
                let s = center.saturating_sub(self.config.hinted_fuzzy_window_radius);
                let e = (center + self.config.hinted_fuzzy_window_radius + n_len).min(buf_len);
                (s, e)
            } else {
                (0, buf_len)
            }
        } else if buf_len <= self.config.max_unhinted_fuzzy_lines {
            (0, buf_len)
        } else {
            return Err(self.no_match_err(file_path, block_index, needle, 0.0, None));
        };

        // Pre-filter candidate windows using anchor-line trigram/first-char overlap on large buffers,
        // and evaluate window lengths `n_len - 1`, `n_len`, `n_len + 1` to tolerate 1-line drift.
        let min_w = if n_len >= 4 { n_len - 1 } else { n_len };
        let max_w = if n_len >= 3 { (n_len + 1).min(buf_len) } else { n_len };

        #[derive(Clone, Copy)]
        struct Candidate {
            start: usize,
            end: usize,
            score: f64,
        }

        let mut raw_candidates: Vec<Candidate> = Vec::new();
        for win_len in min_w..=max_w {
            if scan_start + win_len > scan_end {
                continue;
            }
            for start in scan_start..=(scan_end - win_len) {
                let window = &buffer_lines[start..start + win_len];
                let sim = block_similarity(needle, window);
                // Small proximity tie-breaker (< 0.005) toward `line_hint` when provided.
                let hint_bonus = block.line_hint.map_or(0.0, |h1| {
                    let dist = start.abs_diff(h1.saturating_sub(1));
                    0.004 / (1.0 + dist as f64 / 20.0)
                });
                let length_bonus = if win_len == n_len { 0.002 } else { 0.0 };
                let score = (sim + hint_bonus + length_bonus).min(1.0);
                raw_candidates.push(Candidate {
                    start,
                    end: start + win_len,
                    score,
                });
            }
        }

        raw_candidates.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.start.cmp(&b.start))
        });

        // Deduplicate overlapping windows (keep local peak per overlapping region).
        let mut peaks: Vec<Candidate> = Vec::new();
        for cand in raw_candidates {
            let overlaps_existing = peaks
                .iter()
                .any(|p| cand.start < p.end && p.start < cand.end);
            if !overlaps_existing {
                peaks.push(cand);
                if peaks.len() >= 5 {
                    break;
                }
            }
        }

        let Some(best) = peaks.first().copied() else {
            return Err(self.no_match_err(file_path, block_index, needle, 0.0, None));
        };

        if best.score < self.config.min_fuzzy_similarity {
            return Err(self.no_match_err(
                file_path,
                block_index,
                needle,
                best.score,
                Some(best.start + 1),
            ));
        }

        if let Some(second) = peaks.get(1).copied()
            && second.score >= self.config.min_fuzzy_similarity - self.config.ambiguity_margin
            && (best.score - second.score) < self.config.ambiguity_margin
        {
            return Err(PatchFailureReason::AmbiguousMatch {
                path: file_path.to_string(),
                block_index,
                level: MatchLevel::FuzzyMyers,
                candidate_lines_1: vec![best.start + 1, second.start + 1],
                top_scores: vec![best.score, second.score],
            });
        }

        let projected_replacement = project_replacement_indentation(
            needle,
            &buffer_lines[best.start..best.end],
            &block.replace_lines,
        );

        Ok(MatchResolution {
            start_line_0: best.start,
            end_line_0: best.end,
            level: MatchLevel::FuzzyMyers,
            similarity: best.score,
            projected_replacement,
        })
    }

    fn no_match_err(
        &self,
        file_path: &str,
        block_index: usize,
        needle: &[String],
        best_similarity: f64,
        nearest_line_1: Option<usize>,
    ) -> PatchFailureReason {
        let preview = needle
            .iter()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().chars().take(72).collect::<String>())
            .unwrap_or_default();
        PatchFailureReason::NoMatchFound {
            path: file_path.to_string(),
            block_index,
            snippet_preview: preview,
            best_similarity,
            nearest_line_1,
        }
    }
}

fn find_window_matches<F>(haystack: &[String], needle: &[String], eq_fn: F) -> Vec<usize>
where
    F: Fn(&str, &str) -> bool,
{
    let n = needle.len();
    if n == 0 || n > haystack.len() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for start in 0..=(haystack.len() - n) {
        if (0..n).all(|k| eq_fn(&haystack[start + k], &needle[k])) {
            hits.push(start);
        }
    }
    hits
}

fn find_indent_normalized_matches(haystack: &[String], needle_rel: &[String]) -> Vec<usize> {
    let n = needle_rel.len();
    if n == 0 || n > haystack.len() {
        return Vec::new();
    }
    let mut hits = Vec::new();
    for start in 0..=(haystack.len() - n) {
        let (_, win_rel) = strip_min_indent(&haystack[start..start + n]);
        if win_rel
            .iter()
            .zip(needle_rel.iter())
            .all(|(a, b)| a.trim_end() == b.trim_end())
        {
            hits.push(start);
        }
    }
    hits
}

/// Computes minimum leading column indentation across non-empty lines and returns `(min_cols, deindented_lines)`.
pub fn strip_min_indent(lines: &[String]) -> (usize, Vec<String>) {
    let min_cols = lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| leading_indent_cols(l))
        .min()
        .unwrap_or(0);

    let stripped = lines
        .iter()
        .map(|l| {
            if l.trim().is_empty() {
                String::new()
            } else {
                remove_leading_cols(l, min_cols)
            }
        })
        .collect();
    (min_cols, stripped)
}

/// Projects the indentation delta between `search_lines` and `matched_window` onto `replace_lines`.
pub fn project_replacement_indentation(
    search_lines: &[String],
    matched_window: &[String],
    replace_lines: &[String],
) -> Vec<String> {
    let search_base = search_lines
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| leading_indent_cols(l))
        .min()
        .unwrap_or(0);
    let target_base = matched_window
        .iter()
        .filter(|l| !l.trim().is_empty())
        .map(|l| leading_indent_cols(l))
        .min()
        .unwrap_or(0);

    if search_base == target_base {
        return replace_lines.to_vec();
    }

    // Detect whether target window uses tabs for indentation.
    let uses_tabs = matched_window
        .iter()
        .find(|l| l.starts_with('\t') || l.starts_with(' '))
        .is_some_and(|l| l.starts_with('\t'));

    let delta = target_base as isize - search_base as isize;
    replace_lines
        .iter()
        .map(|line| {
            if line.trim().is_empty() {
                return String::new();
            }
            let cur_cols = leading_indent_cols(line) as isize;
            let new_cols = (cur_cols + delta).max(0) as usize;
            let content = line.trim_start_matches([' ', '\t']);
            let prefix = if uses_tabs {
                let tabs = new_cols / 4;
                let spaces = new_cols % 4;
                format!("{}{}", "\t".repeat(tabs), " ".repeat(spaces))
            } else {
                " ".repeat(new_cols)
            };
            format!("{prefix}{content}")
        })
        .collect()
}

fn leading_indent_cols(line: &str) -> usize {
    let mut cols = 0usize;
    for b in line.bytes() {
        match b {
            b' ' => cols += 1,
            b'\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn remove_leading_cols(line: &str, cols_to_strip: usize) -> String {
    let mut stripped = 0usize;
    let mut byte_idx = 0usize;
    for (idx, ch) in line.char_indices() {
        if stripped >= cols_to_strip {
            byte_idx = idx;
            break;
        }
        match ch {
            ' ' => {
                stripped += 1;
                byte_idx = idx + 1;
            }
            '\t' => {
                stripped += 4;
                byte_idx = idx + 1;
            }
            _ => {
                byte_idx = idx;
                break;
            }
        }
    }
    line[byte_idx..].to_string()
}
