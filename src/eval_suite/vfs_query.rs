use std::collections::{BTreeMap, BTreeSet};

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::mock_fs::{FsAuditEntry, FsSnapshot, VfsNode, VirtualFs};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GrepMatch {
    pub path: String,
    pub line_number: usize,
    pub line_text: String,
}

/// Structural diff computed between two `FsSnapshot` states.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsDiff {
    pub added_files: Vec<String>,
    pub modified_files: Vec<String>,
    pub deleted_files: Vec<String>,
    pub permission_changed: Vec<String>,
    pub added_symlinks: Vec<String>,
}

impl FsDiff {
    pub fn is_empty(&self) -> bool {
        self.added_files.is_empty()
            && self.modified_files.is_empty()
            && self.deleted_files.is_empty()
            && self.permission_changed.is_empty()
            && self.added_symlinks.is_empty()
    }

    pub fn total_changes(&self) -> usize {
        self.added_files.len()
            + self.modified_files.len()
            + self.deleted_files.len()
            + self.permission_changed.len()
            + self.added_symlinks.len()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum DiffLineEdit {
    Context { line: String },
    Added { line: String },
    Removed { line: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedFilePatch {
    pub path: String,
    pub added_lines: usize,
    pub removed_lines: usize,
    pub edits: Vec<DiffLineEdit>,
}

impl UnifiedFilePatch {
    pub fn render_unified(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!("--- a{}\n+++ b{}\n", self.path, self.path));
        for edit in &self.edits {
            match edit {
                DiffLineEdit::Context { line } => {
                    out.push(' ');
                    out.push_str(line);
                    out.push('\n');
                }
                DiffLineEdit::Added { line } => {
                    out.push('+');
                    out.push_str(line);
                    out.push('\n');
                }
                DiffLineEdit::Removed { line } => {
                    out.push('-');
                    out.push_str(line);
                    out.push('\n');
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsAuditSummary {
    pub total_operations: usize,
    pub failed_operations: usize,
    pub permission_denials: usize,
    pub quota_violations: usize,
    pub symlink_loop_errors: usize,
    pub counts_by_operation: BTreeMap<String, usize>,
    pub touched_paths: Vec<String>,
}

impl VfsAuditSummary {
    pub fn from_entries(entries: &[FsAuditEntry]) -> Self {
        let mut summary = Self {
            total_operations: entries.len(),
            ..Self::default()
        };
        let mut paths = BTreeSet::new();
        for entry in entries {
            *summary
                .counts_by_operation
                .entry(entry.operation.clone())
                .or_insert(0) += 1;
            paths.insert(entry.path.clone());
            if !entry.succeeded {
                summary.failed_operations += 1;
                match entry.error_code {
                    Some(EvalErrorCode::VfsPermissionDenied) => summary.permission_denials += 1,
                    Some(EvalErrorCode::VfsQuotaExceeded) => summary.quota_violations += 1,
                    Some(EvalErrorCode::VfsSymlinkLoop) => summary.symlink_loop_errors += 1,
                    _ => {}
                }
            }
        }
        summary.touched_paths = paths.into_iter().collect();
        summary
    }
}

pub(crate) fn compute_fs_diff(
    baseline: &BTreeMap<String, VfsNode>,
    current: &BTreeMap<String, VfsNode>,
) -> FsDiff {
    let mut diff = FsDiff::default();
    let all_paths: BTreeSet<&String> = baseline.keys().chain(current.keys()).collect();
    for path in all_paths {
        match (baseline.get(path), current.get(path)) {
            (None, Some(VfsNode::File { .. })) => diff.added_files.push(path.clone()),
            (None, Some(VfsNode::Symlink { .. })) => diff.added_symlinks.push(path.clone()),
            (Some(VfsNode::File { .. }), None) | (Some(VfsNode::Symlink { .. }), None) => {
                diff.deleted_files.push(path.clone());
            }
            (
                Some(VfsNode::File {
                    content: old_c,
                    permissions: old_p,
                    ..
                }),
                Some(VfsNode::File {
                    content: new_c,
                    permissions: new_p,
                    ..
                }),
            ) => {
                if old_c != new_c {
                    diff.modified_files.push(path.clone());
                }
                if old_p != new_p {
                    diff.permission_changed.push(path.clone());
                }
            }
            _ => {}
        }
    }
    diff
}

/// Computes line-level LCS unified patches for all UTF-8 text files added, modified, or deleted since `baseline`.
pub fn compute_snapshot_line_patches(
    vfs: &VirtualFs,
    baseline: &FsSnapshot,
) -> Vec<UnifiedFilePatch> {
    let diff = vfs.diff_from(baseline);
    let mut patches = Vec::new();

    for added in &diff.added_files {
        if let Some(VfsNode::File { content, .. }) = vfs.nodes.get(added)
            && let Ok(text) = std::str::from_utf8(content)
        {
            let lines: Vec<&str> = text.lines().collect();
            let edits = lines
                .iter()
                .map(|l| DiffLineEdit::Added {
                    line: (*l).to_owned(),
                })
                .collect();
            patches.push(UnifiedFilePatch {
                path: added.clone(),
                added_lines: lines.len(),
                removed_lines: 0,
                edits,
            });
        }
    }

    for modified in &diff.modified_files {
        let old_bytes = baseline.nodes.get(modified).and_then(|n| match n {
            VfsNode::File { content, .. } => Some(content.as_slice()),
            _ => None,
        });
        let new_bytes = vfs.nodes.get(modified).and_then(|n| match n {
            VfsNode::File { content, .. } => Some(content.as_slice()),
            _ => None,
        });
        if let (Some(ob), Some(nb)) = (old_bytes, new_bytes)
            && let (Ok(old_text), Ok(new_text)) = (std::str::from_utf8(ob), std::str::from_utf8(nb))
        {
            patches.push(lcs_line_diff(modified, old_text, new_text));
        }
    }

    for deleted in &diff.deleted_files {
        if let Some(VfsNode::File { content, .. }) = baseline.nodes.get(deleted)
            && let Ok(text) = std::str::from_utf8(content)
        {
            let lines: Vec<&str> = text.lines().collect();
            let edits = lines
                .iter()
                .map(|l| DiffLineEdit::Removed {
                    line: (*l).to_owned(),
                })
                .collect();
            patches.push(UnifiedFilePatch {
                path: deleted.clone(),
                added_lines: 0,
                removed_lines: lines.len(),
                edits,
            });
        }
    }

    patches
}

fn lcs_line_diff(path: &str, old_text: &str, new_text: &str) -> UnifiedFilePatch {
    let old_lines: Vec<&str> = old_text.lines().collect();
    let new_lines: Vec<&str> = new_text.lines().collect();
    let m = old_lines.len();
    let n = new_lines.len();

    // Guard quadratic DP memory on large files by trimming common prefix/suffix first.
    let mut prefix = 0;
    while prefix < m && prefix < n && old_lines[prefix] == new_lines[prefix] {
        prefix += 1;
    }
    let mut old_end = m;
    let mut new_end = n;
    while old_end > prefix && new_end > prefix && old_lines[old_end - 1] == new_lines[new_end - 1] {
        old_end -= 1;
        new_end -= 1;
    }

    let mid_old = &old_lines[prefix..old_end];
    let mid_new = &new_lines[prefix..new_end];

    let mut edits = Vec::with_capacity(m + n);
    for &line in &old_lines[..prefix] {
        edits.push(DiffLineEdit::Context {
            line: line.to_owned(),
        });
    }

    let mut added_lines = 0usize;
    let mut removed_lines = 0usize;

    if mid_old.len().saturating_mul(mid_new.len()) <= 250_000 {
        let rows = mid_old.len();
        let cols = mid_new.len();
        let mut dp = vec![vec![0u32; cols + 1]; rows + 1];
        for i in (0..rows).rev() {
            for j in (0..cols).rev() {
                dp[i][j] = if mid_old[i] == mid_new[j] {
                    dp[i + 1][j + 1] + 1
                } else {
                    dp[i + 1][j].max(dp[i][j + 1])
                };
            }
        }
        let mut i = 0;
        let mut j = 0;
        while i < rows && j < cols {
            if mid_old[i] == mid_new[j] {
                edits.push(DiffLineEdit::Context {
                    line: mid_old[i].to_owned(),
                });
                i += 1;
                j += 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                edits.push(DiffLineEdit::Removed {
                    line: mid_old[i].to_owned(),
                });
                removed_lines += 1;
                i += 1;
            } else {
                edits.push(DiffLineEdit::Added {
                    line: mid_new[j].to_owned(),
                });
                added_lines += 1;
                j += 1;
            }
        }
        while i < rows {
            edits.push(DiffLineEdit::Removed {
                line: mid_old[i].to_owned(),
            });
            removed_lines += 1;
            i += 1;
        }
        while j < cols {
            edits.push(DiffLineEdit::Added {
                line: mid_new[j].to_owned(),
            });
            added_lines += 1;
            j += 1;
        }
    } else {
        for &line in mid_old {
            edits.push(DiffLineEdit::Removed {
                line: line.to_owned(),
            });
            removed_lines += 1;
        }
        for &line in mid_new {
            edits.push(DiffLineEdit::Added {
                line: line.to_owned(),
            });
            added_lines += 1;
        }
    }

    for &line in &old_lines[old_end..] {
        edits.push(DiffLineEdit::Context {
            line: line.to_owned(),
        });
    }

    UnifiedFilePatch {
        path: path.to_owned(),
        added_lines,
        removed_lines,
        edits,
    }
}

/// Renders an ASCII tree view of all paths in `vfs` rooted at `root_path`.
pub fn render_vfs_tree(vfs: &VirtualFs, root_path: &str) -> EvalResult<String> {
    let resolved = vfs.resolve_path(root_path, true)?;
    let prefix = if resolved == "/" {
        "/".to_string()
    } else {
        format!("{resolved}/")
    };
    let mut out = format!("{resolved}\n");
    for (path, node) in &vfs.nodes {
        if path == &resolved {
            continue;
        }
        let Some(rel) = path.strip_prefix(&prefix) else {
            continue;
        };
        if rel.is_empty() {
            continue;
        }
        let depth = rel.split('/').count();
        let indent = "  ".repeat(depth);
        let leaf = rel.rsplit('/').next().unwrap_or(rel);
        match node {
            VfsNode::Directory { .. } => out.push_str(&format!("{indent}{leaf}/\n")),
            VfsNode::File { content, .. } => {
                out.push_str(&format!("{indent}{leaf} ({}B)\n", content.len()));
            }
            VfsNode::Symlink { target, .. } => {
                out.push_str(&format!("{indent}{leaf} -> {target}\n"));
            }
        }
    }
    Ok(out)
}

pub(crate) fn compile_glob_regex(glob: &str) -> EvalResult<Regex> {
    let mut pattern = String::from("^");
    let chars: Vec<char> = glob.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        match chars[i] {
            '*' => {
                if i + 1 < chars.len() && chars[i + 1] == '*' {
                    pattern.push_str(".*");
                    i += 2;
                    if i < chars.len() && chars[i] == '/' {
                        pattern.push_str("/?");
                        i += 1;
                    }
                    continue;
                }
                pattern.push_str("[^/]*");
            }
            '?' => pattern.push_str("[^/]"),
            '.' | '+' | '(' | ')' | '|' | '^' | '$' | '{' | '}' | '[' | ']' | '\\' => {
                pattern.push('\\');
                pattern.push(chars[i]);
            }
            ch => pattern.push(ch),
        }
        i += 1;
    }
    pattern.push('$');
    Regex::new(&pattern).map_err(|err| {
        EvalSuiteError::vfs(
            EvalErrorCode::VfsPathInvalid,
            glob,
            format!("invalid glob pattern: {err}"),
        )
    })
}
