use crate::code_intel::patch::myers::{EditOp, myers_diff_lines};
use crate::code_intel::patch::types::{
    DiffLine, FileEditKind, FilePatchSpec, PatchFailureReason, SearchReplaceBlock, UnifiedHunk,
};

/// Parses a standard multi-file Git or POSIX Unified Diff into structured [`FilePatchSpec`] items.
pub fn parse_unified_diff(patch_text: &str) -> Result<Vec<FilePatchSpec>, PatchFailureReason> {
    let lines: Vec<&str> = patch_text
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect();

    let mut specs: Vec<FilePatchSpec> = Vec::new();
    let mut i = 0usize;

    let mut pending_git_old: Option<String> = None;
    let mut pending_git_new: Option<String> = None;
    let mut pending_is_new = false;
    let mut pending_is_delete = false;
    let mut pending_rename_to: Option<String> = None;

    while i < lines.len() {
        let line = lines[i];

        if let Some(rest) = line.strip_prefix("diff --git ") {
            let (old_p, new_p) = parse_diff_git_paths(rest);
            pending_git_old = old_p;
            pending_git_new = new_p;
            pending_is_new = false;
            pending_is_delete = false;
            pending_rename_to = None;
            i += 1;
            continue;
        }
        if line.starts_with("new file mode ") {
            pending_is_new = true;
            i += 1;
            continue;
        }
        if line.starts_with("deleted file mode ") {
            pending_is_delete = true;
            i += 1;
            continue;
        }
        if let Some(from_p) = line.strip_prefix("rename from ") {
            pending_git_old = Some(clean_diff_path(from_p));
            i += 1;
            continue;
        }
        if let Some(to_p) = line.strip_prefix("rename to ") {
            let cleaned = clean_diff_path(to_p);
            pending_rename_to = Some(cleaned.clone());
            pending_git_new = Some(cleaned);
            i += 1;
            continue;
        }

        // Pure rename or pure delete git entry without `---` / `+++` hunks.
        if (pending_is_delete || pending_rename_to.is_some())
            && (i + 1 >= lines.len() || lines[i + 1].starts_with("diff --git "))
            && !line.starts_with("--- ")
        {
            if pending_is_delete
                && let Some(old_p) = pending_git_old.take()
            {
                specs.push(FilePatchSpec::delete(old_p));
                pending_is_delete = false;
            } else if let (Some(old_p), Some(to_p)) =
                (pending_git_old.take(), pending_rename_to.take())
            {
                specs.push(FilePatchSpec {
                    file_path: old_p,
                    kind: FileEditKind::Rename { to_path: to_p },
                    blocks: Vec::new(),
                });
            }
            i += 1;
            continue;
        }

        if let Some(old_hdr) = line.strip_prefix("--- ") {
            let Some(next_line) = lines.get(i + 1) else {
                return Err(PatchFailureReason::MalformedPatch {
                    message: "unexpected EOF after `---` header".to_string(),
                });
            };
            let Some(new_hdr) = next_line.strip_prefix("+++ ") else {
                i += 1;
                continue;
            };

            let old_raw = old_hdr.split('\t').next().unwrap_or(old_hdr).trim();
            let new_raw = new_hdr.split('\t').next().unwrap_or(new_hdr).trim();
            let is_dev_null_old = old_raw == "/dev/null" || pending_is_new;
            let is_dev_null_new = new_raw == "/dev/null" || pending_is_delete;

            let old_path = clean_diff_path(old_raw);
            let new_path = clean_diff_path(new_raw);
            i += 2;

            let mut hunks = Vec::new();
            while i < lines.len() {
                let cur = lines[i];
                if cur.starts_with("diff --git ") || cur.starts_with("--- ") {
                    break;
                }
                if cur.starts_with("@@ ") {
                    let (hunk, next_idx) = parse_single_unified_hunk(&lines, i)?;
                    hunks.push(hunk);
                    i = next_idx;
                } else {
                    i += 1;
                }
            }

            let kind = if is_dev_null_old {
                FileEditKind::Create
            } else if is_dev_null_new {
                FileEditKind::Delete
            } else if let Some(to_p) = pending_rename_to.take() {
                FileEditKind::Rename { to_path: to_p }
            } else if !old_path.is_empty() && !new_path.is_empty() && old_path != new_path {
                FileEditKind::Rename {
                    to_path: new_path.clone(),
                }
            } else {
                FileEditKind::Modify
            };

            let primary_path = if is_dev_null_old {
                if !new_path.is_empty() {
                    new_path
                } else {
                    pending_git_new.take().unwrap_or_default()
                }
            } else if !old_path.is_empty() {
                old_path
            } else {
                pending_git_old.take().unwrap_or(new_path)
            };

            let blocks: Vec<SearchReplaceBlock> = hunks
                .into_iter()
                .map(|h| SearchReplaceBlock {
                    search_lines: h.search_lines(),
                    replace_lines: h.replace_lines(),
                    line_hint: (h.old_start > 0).then_some(h.old_start),
                    section_header: h.section_header,
                })
                .collect();

            specs.push(FilePatchSpec {
                file_path: primary_path,
                kind,
                blocks,
            });

            pending_git_old = None;
            pending_git_new = None;
            pending_is_new = false;
            pending_is_delete = false;
            continue;
        }

        i += 1;
    }

    if specs.is_empty() {
        return Err(PatchFailureReason::MalformedPatch {
            message: "no unified diff file headers (`---` / `+++`) found".to_string(),
        });
    }
    Ok(specs)
}

fn parse_single_unified_hunk(
    lines: &[&str],
    start_idx: usize,
) -> Result<(UnifiedHunk, usize), PatchFailureReason> {
    let header = lines[start_idx];
    let after_at = header.strip_prefix("@@ ").ok_or_else(|| {
        PatchFailureReason::MalformedPatch {
            message: format!("invalid hunk header: `{header}`"),
        }
    })?;
    let Some((coords, tail)) = after_at.split_once(" @@") else {
        return Err(PatchFailureReason::MalformedPatch {
            message: format!("unterminated `@@` hunk header: `{header}`"),
        });
    };
    let section_header = {
        let t = tail.trim();
        (!t.is_empty()).then(|| t.to_string())
    };
    let mut parts = coords.split_whitespace();
    let (old_start, old_count) = parse_hunk_range(parts.next().unwrap_or("-1,0"), '-')?;
    let (new_start, new_count) = parse_hunk_range(parts.next().unwrap_or("+1,0"), '+')?;

    let mut diff_lines = Vec::new();
    let mut no_newline_at_eof = false;
    let mut i = start_idx + 1;

    while i < lines.len() {
        let l = lines[i];
        if l.starts_with("@@ ")
            || l.starts_with("diff --git ")
            || (l.starts_with("--- ") && lines.get(i + 1).is_some_and(|n| n.starts_with("+++ ")))
        {
            break;
        }
        if l.starts_with("\\ No newline at end of file") {
            no_newline_at_eof = true;
            i += 1;
            continue;
        }
        if let Some(added) = l.strip_prefix('+') {
            diff_lines.push(DiffLine::Add(added.to_string()));
        } else if let Some(removed) = l.strip_prefix('-') {
            diff_lines.push(DiffLine::Remove(removed.to_string()));
        } else if let Some(ctx) = l.strip_prefix(' ') {
            diff_lines.push(DiffLine::Context(ctx.to_string()));
        } else if l.is_empty() {
            // Trailing trailing-space stripped blank context line inside hunk (unless at trailing EOF).
            let has_more_hunk_lines = lines[i + 1..].iter().any(|rem| {
                rem.starts_with('+')
                    || rem.starts_with('-')
                    || rem.starts_with(' ')
                    || rem.starts_with("@@ ")
            });
            if has_more_hunk_lines
                && !lines.get(i + 1).is_some_and(|n| {
                    n.starts_with("@@ ") || n.starts_with("diff --git ") || n.starts_with("--- ")
                })
            {
                diff_lines.push(DiffLine::Context(String::new()));
            } else {
                i += 1;
                break;
            }
        } else {
            break;
        }
        i += 1;
    }

    Ok((
        UnifiedHunk {
            old_start,
            old_count,
            new_start,
            new_count,
            section_header,
            lines: diff_lines,
            no_newline_at_eof,
        },
        i,
    ))
}

fn parse_hunk_range(token: &str, prefix: char) -> Result<(usize, usize), PatchFailureReason> {
    let body = token.strip_prefix(prefix).ok_or_else(|| {
        PatchFailureReason::MalformedPatch {
            message: format!("expected `{prefix}` in hunk range `{token}`"),
        }
    })?;
    if let Some((s, c)) = body.split_once(',') {
        let start = s.parse::<usize>().map_err(|_| PatchFailureReason::MalformedPatch {
            message: format!("invalid hunk start `{s}`"),
        })?;
        let count = c.parse::<usize>().map_err(|_| PatchFailureReason::MalformedPatch {
            message: format!("invalid hunk count `{c}`"),
        })?;
        Ok((start, count))
    } else {
        let start = body
            .parse::<usize>()
            .map_err(|_| PatchFailureReason::MalformedPatch {
                message: format!("invalid hunk line `{body}`"),
            })?;
        Ok((start, 1))
    }
}

fn parse_diff_git_paths(rest: &str) -> (Option<String>, Option<String>) {
    let mut parts = rest.split_whitespace();
    let old_p = parts.next().map(clean_diff_path);
    let new_p = parts.next().map(clean_diff_path);
    (old_p, new_p)
}

pub fn clean_diff_path(raw: &str) -> String {
    let unquoted = raw.trim().trim_matches('"');
    if unquoted == "/dev/null" {
        return String::new();
    }
    unquoted
        .strip_prefix("a/")
        .or_else(|| unquoted.strip_prefix("b/"))
        .unwrap_or(unquoted)
        .trim_start_matches("./")
        .to_string()
}

/// Generates a clean unified diff string between `old_text` and `new_text` with `context_lines` surrounding lines.
pub fn generate_unified_diff(
    old_path: &str,
    new_path: &str,
    old_text: &str,
    new_text: &str,
    context_lines: usize,
) -> String {
    if old_text == new_text && old_path == new_path {
        return String::new();
    }
    let old_lines: Vec<&str> = split_logical_lines(old_text);
    let new_lines: Vec<&str> = split_logical_lines(new_text);
    let ops = myers_diff_lines(&old_lines, &new_lines);

    let change_indices: Vec<usize> = ops
        .iter()
        .enumerate()
        .filter_map(|(idx, op)| (!matches!(op, EditOp::Equal(_, _))).then_some(idx))
        .collect();

    if change_indices.is_empty() {
        return String::new();
    }

    let mut groups: Vec<(usize, usize)> = Vec::new();
    for &ci in &change_indices {
        let g_start = ci.saturating_sub(context_lines);
        let g_end = (ci + 1 + context_lines).min(ops.len());
        if let Some(last) = groups.last_mut()
            && g_start <= last.1
        {
            last.1 = last.1.max(g_end);
        } else {
            groups.push((g_start, g_end));
        }
    }

    let mut out = String::new();
    out.push_str(&format!("--- a/{old_path}\n+++ b/{new_path}\n"));

    for (g_start, g_end) in groups {
        let slice = &ops[g_start..g_end];
        let mut old_start_1 = 1usize;
        let mut new_start_1 = 1usize;
        if let Some(first_op) = slice.first() {
            match *first_op {
                EditOp::Equal(oi, ni) => {
                    old_start_1 = oi + 1;
                    new_start_1 = ni + 1;
                }
                EditOp::Delete(oi) => {
                    old_start_1 = oi + 1;
                    new_start_1 = count_new_before(&ops[..g_start]) + 1;
                }
                EditOp::Insert(ni) => {
                    old_start_1 = count_old_before(&ops[..g_start]) + 1;
                    new_start_1 = ni + 1;
                }
            }
        }
        let old_cnt = slice
            .iter()
            .filter(|op| matches!(op, EditOp::Equal(_, _) | EditOp::Delete(_)))
            .count();
        let new_cnt = slice
            .iter()
            .filter(|op| matches!(op, EditOp::Equal(_, _) | EditOp::Insert(_)))
            .count();

        if old_cnt == 0 {
            old_start_1 = old_start_1.saturating_sub(1);
        }
        if new_cnt == 0 {
            new_start_1 = new_start_1.saturating_sub(1);
        }

        out.push_str(&format!(
            "@@ -{old_start_1},{old_cnt} +{new_start_1},{new_cnt} @@\n"
        ));
        for op in slice {
            match *op {
                EditOp::Equal(oi, _) => {
                    out.push(' ');
                    out.push_str(old_lines[oi]);
                    out.push('\n');
                }
                EditOp::Delete(oi) => {
                    out.push('-');
                    out.push_str(old_lines[oi]);
                    out.push('\n');
                }
                EditOp::Insert(ni) => {
                    out.push('+');
                    out.push_str(new_lines[ni]);
                    out.push('\n');
                }
            }
        }
    }

    out
}

fn split_logical_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let stripped = text.strip_suffix('\n').unwrap_or(text);
    stripped
        .split('\n')
        .map(|l| l.strip_suffix('\r').unwrap_or(l))
        .collect()
}

fn count_old_before(ops: &[EditOp]) -> usize {
    ops.iter()
        .filter(|op| matches!(op, EditOp::Equal(_, _) | EditOp::Delete(_)))
        .count()
}

fn count_new_before(ops: &[EditOp]) -> usize {
    ops.iter()
        .filter(|op| matches!(op, EditOp::Equal(_, _) | EditOp::Insert(_)))
        .count()
}
