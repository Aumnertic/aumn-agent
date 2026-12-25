use crate::code_intel::patch::types::{
    FileEditKind, FilePatchSpec, PatchDialect, PatchFailureReason, SearchReplaceBlock,
};
use crate::code_intel::patch::unified_diff::{clean_diff_path, parse_unified_diff};

/// Auto-detects or parses a multi-file patch in Unified Diff, Aider/Cline `SEARCH/REPLACE`, or V4A `*** Begin Patch` format.
pub fn parse_patch(
    text: &str,
    dialect: PatchDialect,
) -> Result<Vec<FilePatchSpec>, PatchFailureReason> {
    let effective = match dialect {
        PatchDialect::Auto => detect_patch_dialect(text),
        explicit => explicit,
    };
    match effective {
        PatchDialect::V4aPatch => parse_v4a_patch(text),
        PatchDialect::SearchReplace => parse_search_replace_blocks(text),
        PatchDialect::UnifiedDiff | PatchDialect::Auto => parse_unified_diff(text),
    }
}

pub fn detect_patch_dialect(text: &str) -> PatchDialect {
    for line in text.lines() {
        let t = line.trim();
        if t.starts_with("*** Begin Patch")
            || t.starts_with("*** Update File:")
            || t.starts_with("*** Add File:")
            || t.starts_with("*** Delete File:")
        {
            return PatchDialect::V4aPatch;
        }
        if is_search_fence_open(t).is_some() {
            return PatchDialect::SearchReplace;
        }
        if line.starts_with("diff --git ")
            || (line.starts_with("--- ") && text.contains("\n+++ "))
        {
            return PatchDialect::UnifiedDiff;
        }
    }
    PatchDialect::UnifiedDiff
}

/// Parses Aider (`<<<<<<< SEARCH` / `=======` / `>>>>>>> REPLACE`) and Cline (`------- SEARCH` / `=======` / `+++++++ REPLACE`) edit blocks.
pub fn parse_search_replace_blocks(text: &str) -> Result<Vec<FilePatchSpec>, PatchFailureReason> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    let mut grouped: Vec<FilePatchSpec> = Vec::new();
    let mut current_file: Option<String> = None;
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if let Some(line_hint) = is_search_fence_open(trimmed) {
            let target_file = current_file
                .clone()
                .or_else(|| infer_preceding_file_path(&lines, i))
                .ok_or_else(|| PatchFailureReason::MalformedPatch {
                    message: format!(
                        "SEARCH/REPLACE block at line {} has no preceding target file path",
                        i + 1
                    ),
                })?;

            i += 1;
            let mut search_lines = Vec::new();
            let mut found_sep = false;
            while i < lines.len() {
                if is_divider_fence(lines[i].trim()) {
                    found_sep = true;
                    i += 1;
                    break;
                }
                search_lines.push(lines[i].to_string());
                i += 1;
            }
            if !found_sep {
                return Err(PatchFailureReason::MalformedPatch {
                    message: format!("unterminated SEARCH block for `{target_file}` (missing `=======`)"),
                });
            }

            let mut replace_lines = Vec::new();
            let mut found_close = false;
            while i < lines.len() {
                if is_replace_fence_close(lines[i].trim()) {
                    found_close = true;
                    i += 1;
                    break;
                }
                replace_lines.push(lines[i].to_string());
                i += 1;
            }
            if !found_close {
                return Err(PatchFailureReason::MalformedPatch {
                    message: format!(
                        "unterminated REPLACE block for `{target_file}` (missing `>>>>>>> REPLACE`)"
                    ),
                });
            }

            let is_create = search_lines.is_empty() && !replace_lines.is_empty();
            let block = SearchReplaceBlock {
                search_lines,
                replace_lines,
                line_hint,
                section_header: None,
            };

            if let Some(existing) = grouped.iter_mut().find(|s| s.file_path == target_file) {
                existing.blocks.push(block);
            } else {
                grouped.push(FilePatchSpec {
                    file_path: target_file,
                    kind: if is_create {
                        FileEditKind::Create
                    } else {
                        FileEditKind::Modify
                    },
                    blocks: vec![block],
                });
            }
            continue;
        }

        if let Some(path_cand) = extract_file_header_candidate(trimmed) {
            current_file = Some(path_cand);
        }
        i += 1;
    }

    if grouped.is_empty() {
        return Err(PatchFailureReason::MalformedPatch {
            message: "no SEARCH/REPLACE blocks found".to_string(),
        });
    }
    Ok(grouped)
}

fn is_search_fence_open(trimmed: &str) -> Option<Option<usize>> {
    if trimmed.starts_with("<<<<<<< SEARCH")
        || trimmed == "<<<<<<< HEAD"
        || trimmed.starts_with("------- SEARCH")
    {
        let hint = trimmed
            .find("line:")
            .or_else(|| trimmed.find("LINE:"))
            .and_then(|pos| {
                let tail = &trimmed[pos + 5..];
                let digits: String = tail
                    .trim_start()
                    .chars()
                    .take_while(char::is_ascii_digit)
                    .collect();
                digits.parse::<usize>().ok()
            });
        Some(hint)
    } else {
        None
    }
}

fn is_divider_fence(trimmed: &str) -> bool {
    trimmed.len() >= 7 && trimmed.bytes().all(|b| b == b'=')
}

fn is_replace_fence_close(trimmed: &str) -> bool {
    trimmed.starts_with(">>>>>>> REPLACE")
        || trimmed == ">>>>>>>"
        || trimmed.starts_with(">>>>>>> UPDATED")
        || trimmed.starts_with("+++++++ REPLACE")
}

fn infer_preceding_file_path(lines: &[&str], search_idx: usize) -> Option<String> {
    let min_idx = search_idx.saturating_sub(6);
    for idx in (min_idx..search_idx).rev() {
        if let Some(p) = extract_file_header_candidate(lines[idx].trim()) {
            return Some(p);
        }
    }
    None
}

fn extract_file_header_candidate(trimmed: &str) -> Option<String> {
    if trimmed.is_empty() {
        return None;
    }
    // Check fenced code header ```` ```rust src/foo.rs ```` or ```` ```src/foo.rs ````
    if let Some(fence_rest) = trimmed.strip_prefix("```") {
        let rest = fence_rest.trim();
        if rest.is_empty() {
            return None;
        }
        for tok in rest.split_whitespace().rev() {
            if looks_like_repo_file_path(tok) {
                return Some(clean_diff_path(tok));
            }
        }
        return None;
    }

    // Check explicit prefixes (`File: path`, `// filepath: path`, `# path`, `**path**`, `` `path` ``)
    let mut s = trimmed
        .trim_start_matches('#')
        .trim_start_matches("//")
        .trim_start_matches("--")
        .trim();
    for prefix in ["filepath:", "File:", "file:", "Path:", "path:"] {
        if let Some(rest) = s.strip_prefix(prefix) {
            s = rest.trim();
            break;
        }
    }
    s = s
        .trim_end_matches(':')
        .trim_matches('*')
        .trim_matches('`')
        .trim_matches('"')
        .trim();
    looks_like_repo_file_path(s).then(|| clean_diff_path(s))
}

fn looks_like_repo_file_path(s: &str) -> bool {
    if s.is_empty() || s.contains(' ') || s.starts_with("http://") || s.starts_with("https://") {
        return false;
    }
    let has_ext = s
        .rsplit_once('.')
        .is_some_and(|(base, ext)| !base.is_empty() && !ext.is_empty() && ext.len() <= 10 && ext.chars().all(char::is_alphanumeric));
    (has_ext || s.contains('/'))
        && s.chars().all(|c| c.is_alphanumeric() || matches!(c, '/' | '.' | '_' | '-'))
}

/// Parses V4A structured patches (`*** Begin Patch`, `*** Update File:`, `*** Add File:`, `*** Delete File:`).
pub fn parse_v4a_patch(text: &str) -> Result<Vec<FilePatchSpec>, PatchFailureReason> {
    let lines: Vec<&str> = text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();
    let mut specs = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.starts_with("*** Begin Patch") || trimmed.starts_with("*** End Patch") || trimmed.is_empty() {
            i += 1;
            continue;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Add File:") {
            let path = clean_diff_path(raw_path.trim());
            i += 1;
            let mut created_lines = Vec::new();
            while i < lines.len() && !lines[i].trim_start().starts_with("*** ") {
                let l = lines[i];
                created_lines.push(l.strip_prefix('+').unwrap_or(l).to_string());
                i += 1;
            }
            specs.push(FilePatchSpec::create(path, created_lines));
            continue;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Delete File:") {
            let path = clean_diff_path(raw_path.trim());
            specs.push(FilePatchSpec::delete(path));
            i += 1;
            continue;
        }

        if let Some(raw_path) = trimmed.strip_prefix("*** Update File:") {
            let path = clean_diff_path(raw_path.trim());
            i += 1;
            let mut kind = FileEditKind::Modify;
            if let Some(move_line) = lines.get(i)
                && let Some(to_raw) = move_line.trim().strip_prefix("*** Move to:")
            {
                kind = FileEditKind::Rename {
                    to_path: clean_diff_path(to_raw.trim()),
                };
                i += 1;
            }

            let mut blocks = Vec::new();
            let mut cur_search = Vec::new();
            let mut cur_replace = Vec::new();
            let mut cur_header: Option<String> = None;

            let flush_block = |search: &mut Vec<String>,
                               replace: &mut Vec<String>,
                               hdr: &mut Option<String>,
                               out: &mut Vec<SearchReplaceBlock>| {
                if !search.is_empty() || !replace.is_empty() {
                    out.push(SearchReplaceBlock {
                        search_lines: std::mem::take(search),
                        replace_lines: std::mem::take(replace),
                        line_hint: None,
                        section_header: hdr.take(),
                    });
                }
            };

            while i < lines.len() && !lines[i].trim_start().starts_with("*** ") {
                let l = lines[i];
                if let Some(h) = l.strip_prefix("@@") {
                    flush_block(&mut cur_search, &mut cur_replace, &mut cur_header, &mut blocks);
                    let ht = h.trim();
                    cur_header = (!ht.is_empty()).then(|| ht.to_string());
                } else if let Some(added) = l.strip_prefix('+') {
                    cur_replace.push(added.to_string());
                } else if let Some(removed) = l.strip_prefix('-') {
                    cur_search.push(removed.to_string());
                } else if let Some(ctx) = l.strip_prefix(' ') {
                    cur_search.push(ctx.to_string());
                    cur_replace.push(ctx.to_string());
                } else if l.is_empty() {
                    cur_search.push(String::new());
                    cur_replace.push(String::new());
                }
                i += 1;
            }
            flush_block(&mut cur_search, &mut cur_replace, &mut cur_header, &mut blocks);
            specs.push(FilePatchSpec {
                file_path: path,
                kind,
                blocks,
            });
            continue;
        }

        i += 1;
    }

    if specs.is_empty() {
        return Err(PatchFailureReason::MalformedPatch {
            message: "no V4A `*** Update/Add/Delete File:` sections found".to_string(),
        });
    }
    Ok(specs)
}
