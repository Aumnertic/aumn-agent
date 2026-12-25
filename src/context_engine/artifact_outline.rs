//! Content-Type Detection, Structural Outline Extraction & UTF-8 Safe Preview Utilities.
//!
//! Classifies raw tool outputs into semantic payload categories (`JsonDocument`, `JsonLines`,
//! `UnifiedDiff`, `DiagnosticBuildLog`, `SourceCode`, `PlainText`) and generates structural
//! summaries (top-level JSON schema shape, git diff file `+`/`-` stats, code symbol index)
//! along with char-boundary-safe UTF-8 string truncation.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Detected semantic content format of an offloaded tool output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactContentKind {
    JsonDocument,
    JsonLines,
    UnifiedDiff,
    DiagnosticBuildLog,
    SourceCode,
    PlainText,
}

impl ArtifactContentKind {
    /// Snake-case label used in preview headers and wire metadata.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::JsonDocument => "json_document",
            Self::JsonLines => "json_lines",
            Self::UnifiedDiff => "unified_diff",
            Self::DiagnosticBuildLog => "diagnostic_build_log",
            Self::SourceCode => "source_code",
            Self::PlainText => "plain_text",
        }
    }
}

/// Truncates `text` safely at a valid UTF-8 scalar boundary to at most `max_chars` characters.
pub fn truncate_utf8_chars(text: &str, max_chars: usize) -> String {
    match text.char_indices().nth(max_chars) {
        None => text.to_owned(),
        Some((byte_idx, _)) => format!("{}…[truncated]", &text[..byte_idx]),
    }
}

/// Classifies the content format of `raw` using structural syntax and diagnostic regex heuristics.
pub fn detect_content_kind(
    raw: &str,
    lines: &[&str],
    tool_hint: Option<&str>,
    diagnostic_re: &Regex,
) -> ArtifactContentKind {
    let trimmed = raw.trim();
    if (trimmed.starts_with('{') && trimmed.ends_with('}'))
        || (trimmed.starts_with('[') && trimmed.ends_with(']'))
    {
        if serde_json::from_str::<Value>(trimmed).is_ok() {
            return ArtifactContentKind::JsonDocument;
        }
    }

    let sample_non_empty: Vec<&str> = lines
        .iter()
        .copied()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(6)
        .collect();
    if sample_non_empty.len() >= 3
        && sample_non_empty
            .iter()
            .all(|l| l.starts_with('{') && l.ends_with('}'))
    {
        return ArtifactContentKind::JsonLines;
    }

    if lines
        .iter()
        .take(25)
        .any(|l| l.starts_with("diff --git ") || l.starts_with("@@ -"))
    {
        return ArtifactContentKind::UnifiedDiff;
    }

    let diag_hits = lines
        .iter()
        .take(200)
        .filter(|l| diagnostic_re.is_match(l))
        .count();
    let is_exec_tool = tool_hint.is_some_and(|t| {
        let tl = t.to_ascii_lowercase();
        tl.contains("bash")
            || tl.contains("command")
            || tl.contains("cargo")
            || tl.contains("test")
    });
    if diag_hits >= 2 || (is_exec_tool && diag_hits >= 1) {
        return ArtifactContentKind::DiagnosticBuildLog;
    }

    let code_markers = lines
        .iter()
        .take(80)
        .filter(|l| {
            let s = l.trim_start();
            s.starts_with("use ")
                || s.starts_with("pub fn ")
                || s.starts_with("fn ")
                || s.starts_with("pub struct ")
                || s.starts_with("import ")
                || s.starts_with("export ")
                || s.starts_with("def ")
                || s.starts_with("class ")
        })
        .count();
    if code_markers >= 2 {
        return ArtifactContentKind::SourceCode;
    }

    ArtifactContentKind::PlainText
}

/// Synthesizes a compact 1-line structural outline tailored to `kind`.
pub fn build_structural_outline(
    kind: ArtifactContentKind,
    raw: &str,
    lines: &[&str],
    diagnostic_re: &Regex,
    symbol_re: &Regex,
) -> String {
    match kind {
        ArtifactContentKind::JsonDocument => summarize_json_structure(raw),
        ArtifactContentKind::JsonLines => {
            let non_empty = lines.iter().filter(|l| !l.trim().is_empty()).count();
            let sample_keys = lines
                .iter()
                .find(|l| l.trim().starts_with('{'))
                .and_then(|first| serde_json::from_str::<Value>(first).ok())
                .and_then(|v| {
                    v.as_object().map(|m| {
                        m.keys()
                            .take(8)
                            .cloned()
                            .collect::<Vec<_>>()
                            .join(", ")
                    })
                })
                .unwrap_or_else(|| "scalar/array records".to_owned());
            format!("JSONL stream: {non_empty} records; sample keys: [{sample_keys}]")
        }
        ArtifactContentKind::UnifiedDiff => summarize_unified_diff(lines),
        ArtifactContentKind::SourceCode => {
            let mut symbols = Vec::new();
            for (idx, &line) in lines.iter().enumerate() {
                if symbol_re.is_match(line) {
                    symbols.push(format!(
                        "L{}: {}",
                        idx + 1,
                        truncate_utf8_chars(line.trim(), 72)
                    ));
                    if symbols.len() >= 10 {
                        break;
                    }
                }
            }
            if symbols.is_empty() {
                format!("Source file ({} lines)", lines.len())
            } else {
                format!("Top symbols: {}", symbols.join(" | "))
            }
        }
        ArtifactContentKind::DiagnosticBuildLog => {
            let diag_total = lines.iter().filter(|l| diagnostic_re.is_match(l)).count();
            format!(
                "Diagnostic/build log: {} lines ({diag_total} diagnostic signal lines)",
                lines.len()
            )
        }
        ArtifactContentKind::PlainText => {
            format!("Text payload: {} lines, {} bytes", lines.len(), raw.len())
        }
    }
}

/// Summarizes top-level keys, types, and array cardinalities of a JSON document.
pub fn summarize_json_structure(raw: &str) -> String {
    let Ok(val) = serde_json::from_str::<Value>(raw.trim()) else {
        return "Malformed/truncated JSON payload".to_owned();
    };
    match val {
        Value::Object(map) => {
            let mut fields = Vec::new();
            for (k, v) in map.iter().take(12) {
                fields.push(format!("{k}: {}", json_value_shape(v)));
            }
            let suffix = if map.len() > 12 {
                format!(", +{} more keys", map.len() - 12)
            } else {
                String::new()
            };
            format!(
                "JSON Object ({} keys): {{{}{suffix}}}",
                map.len(),
                fields.join(", ")
            )
        }
        Value::Array(arr) => {
            let elem_shape = arr
                .first()
                .map_or_else(|| "empty".to_owned(), json_value_shape);
            format!("JSON Array (len={}): element_shape={elem_shape}", arr.len())
        }
        other => format!("JSON Scalar ({})", json_value_shape(&other)),
    }
}

fn json_value_shape(v: &Value) -> String {
    match v {
        Value::Null => "null".to_owned(),
        Value::Bool(_) => "bool".to_owned(),
        Value::Number(_) => "number".to_owned(),
        Value::String(s) => format!("string({}B)", s.len()),
        Value::Array(a) => format!("array[{}]", a.len()),
        Value::Object(o) => format!("object{{{}}}", o.len()),
    }
}

/// Summarizes touched file paths and total line additions/deletions in a unified diff.
pub fn summarize_unified_diff(lines: &[&str]) -> String {
    let mut files = Vec::new();
    let mut additions = 0_usize;
    let mut deletions = 0_usize;

    for &line in lines {
        if let Some(rest) = line.strip_prefix("+++ b/") {
            if !files.contains(&rest) {
                files.push(rest);
            }
        } else if line.starts_with('+') && !line.starts_with("+++") {
            additions += 1;
        } else if line.starts_with('-') && !line.starts_with("---") {
            deletions += 1;
        }
    }

    let preview_files: Vec<&str> = files.iter().copied().take(6).collect();
    let extra = if files.len() > 6 {
        format!(" (+{} more)", files.len() - 6)
    } else {
        String::new()
    };
    format!(
        "Unified diff across {} files (+{additions}/-{deletions}): [{}]{extra}",
        files.len(),
        preview_files.join(", ")
    )
}
