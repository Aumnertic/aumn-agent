use std::collections::{BTreeMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::code_intel::dep_graph::RepoGraph;
use crate::code_intel::lsp::BuildCheckReport;
use crate::code_intel::repomap::{PageRankConfig, RepoMapBuilder, RepoMapQuery, estimate_tokens};
use crate::code_intel::types::LineIndex;
use crate::code_intel::workbench::blast_radius::BlastRadiusReport;
use crate::code_intel::workbench::semantic_diff::SemanticDiffReport;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSectionKind {
    CompilerDiagnostics,
    ErrorSpanWindows,
    FocalSymbols,
    SemanticDiffAndImpact,
    RepositoryMap,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PackedContextSection {
    pub kind: ContextSectionKind,
    pub title: String,
    pub body: String,
    pub estimated_tokens: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PackedAgentContext {
    pub sections: Vec<PackedContextSection>,
    pub total_estimated_tokens: usize,
    pub max_token_budget: usize,
    pub omitted_sections: usize,
}

impl PackedAgentContext {
    pub fn render_prompt(&self) -> String {
        let mut out = String::new();
        for (idx, sec) in self.sections.iter().enumerate() {
            if idx > 0 {
                out.push_str("\n\n");
            }
            out.push_str("## ");
            out.push_str(&sec.title);
            out.push('\n');
            out.push_str(sec.body.trim_end());
        }
        out
    }
}

#[derive(Debug, Clone)]
pub struct ContextPackRequest<'a> {
    pub max_tokens: usize,
    pub focal_identifiers: HashSet<String>,
    pub active_files: HashSet<String>,
    pub recently_edited_files: HashSet<String>,
    pub file_contents: &'a BTreeMap<String, String>,
    pub build_report: Option<&'a BuildCheckReport>,
    pub semantic_diff: Option<&'a SemanticDiffReport>,
    pub blast_radius: Option<&'a BlastRadiusReport>,
    pub error_context_radius_lines: usize,
}

impl<'a> ContextPackRequest<'a> {
    pub fn new(max_tokens: usize, file_contents: &'a BTreeMap<String, String>) -> Self {
        Self {
            max_tokens,
            focal_identifiers: HashSet::new(),
            active_files: HashSet::new(),
            recently_edited_files: HashSet::new(),
            file_contents,
            build_report: None,
            semantic_diff: None,
            blast_radius: None,
            error_context_radius_lines: 6,
        }
    }
}

/// Allocates an LLM token budget across compiler diagnostics, code windows, focal symbols,
/// blast-radius alerts, and an Aider-style PageRank Repository Map.
#[derive(Debug, Clone, Default)]
pub struct ContextPacker {
    pub pagerank_config: PageRankConfig,
}

impl ContextPacker {
    pub fn new(pagerank_config: PageRankConfig) -> Self {
        Self { pagerank_config }
    }

    pub fn pack(&self, graph: &RepoGraph, req: &ContextPackRequest<'_>) -> PackedAgentContext {
        let mut sections = Vec::new();
        let mut used_tokens = 0usize;
        let mut omitted_sections = 0usize;

        let try_push = |kind: ContextSectionKind,
                        title: &str,
                        raw_body: String,
                        max_share: usize,
                        used: &mut usize,
                        omitted: &mut usize,
                        out: &mut Vec<PackedContextSection>| {
            if raw_body.trim().is_empty() {
                return;
            }
            let remaining = req.max_tokens.saturating_sub(*used);
            let cap = remaining.min(max_share);
            if cap < 24 {
                *omitted += 1;
                return;
            }
            let fitted = fit_text_to_token_cap(&raw_body, cap);
            let est = estimate_tokens(&fitted);
            if est == 0 || *used + est > req.max_tokens {
                *omitted += 1;
                return;
            }
            *used += est;
            out.push(PackedContextSection {
                kind,
                title: title.to_string(),
                body: fitted,
                estimated_tokens: est,
            });
        };

        // Tier 1: Compiler & Test Diagnostics (up to 30% of budget).
        if let Some(report) = req.build_report
            && !report.is_clean()
        {
            let diag_text = report.format_for_agent_prompt(16);
            try_push(
                ContextSectionKind::CompilerDiagnostics,
                "Active Build & Test Diagnostics",
                diag_text,
                (req.max_tokens * 30) / 100,
                &mut used_tokens,
                &mut omitted_sections,
                &mut sections,
            );

            // Tier 2: Source code windows centered around failing diagnostic lines (up to 25% of budget).
            let windows = extract_diagnostic_code_windows(
                report,
                req.file_contents,
                req.error_context_radius_lines,
            );
            try_push(
                ContextSectionKind::ErrorSpanWindows,
                "Diagnostic Source Windows",
                windows,
                (req.max_tokens * 25) / 100,
                &mut used_tokens,
                &mut omitted_sections,
                &mut sections,
            );
        }

        // Tier 3: Full implementations of focal symbols explicitly mentioned in the task (up to 35% of budget).
        if !req.focal_identifiers.is_empty() {
            let focal_text = render_focal_symbol_bodies(graph, &req.focal_identifiers, req.file_contents);
            try_push(
                ContextSectionKind::FocalSymbols,
                "Focal Symbol Implementations",
                focal_text,
                (req.max_tokens * 35) / 100,
                &mut used_tokens,
                &mut omitted_sections,
                &mut sections,
            );
        }

        // Tier 4: Semantic Diff & Blast-Radius Impact Summary (up to 20% of budget).
        if req.semantic_diff.is_some() || req.blast_radius.is_some() {
            let mut impact_buf = String::new();
            if let Some(sd) = req.semantic_diff {
                impact_buf.push_str(&sd.render_markdown_summary());
            }
            if let Some(br) = req.blast_radius {
                impact_buf.push_str(&format!(
                    "\nBlast Radius: severity={:?}, risk={:.2}, direct_dependents={}, transitive_dependents={}, affected_files={}\n",
                    br.severity,
                    br.risk_score,
                    br.directly_impacted.len(),
                    br.transitively_impacted.len(),
                    br.affected_files.len()
                ));
                for imp in br.directly_impacted.iter().take(8) {
                    impact_buf.push_str(&format!(
                        "- `{}` in `{}` (score {:.2}, chain: {})\n",
                        imp.qualified_name,
                        imp.file_path,
                        imp.impact_score,
                        imp.propagation_chain.join(" -> ")
                    ));
                }
            }
            try_push(
                ContextSectionKind::SemanticDiffAndImpact,
                "Change Impact & Blast Radius",
                impact_buf,
                (req.max_tokens * 20) / 100,
                &mut used_tokens,
                &mut omitted_sections,
                &mut sections,
            );
        }

        // Tier 5: Aider-style PageRank Repository Map dynamically fitted to the exact remaining budget!
        let remaining_for_map = req.max_tokens.saturating_sub(used_tokens);
        if remaining_for_map >= 32 {
            let mut map_idents = req.focal_identifiers.clone();
            if let Some(rep) = req.build_report {
                for tf in &rep.test_failures {
                    map_idents.insert(tf.test_name.clone());
                }
            }
            let query = RepoMapQuery {
                chat_files: req.active_files.clone(),
                recently_edited_files: req.recently_edited_files.clone(),
                mentioned_identifiers: map_idents,
                max_tokens: remaining_for_map.saturating_sub(8),
                exclude_chat_files_from_output: !req.active_files.is_empty(),
                include_doc_summaries: true,
            };
            let builder = RepoMapBuilder::new(graph, self.pagerank_config.clone());
            let rendered_map = builder.build_map(&query);
            if !rendered_map.rendered.is_empty()
                && used_tokens + rendered_map.estimated_tokens <= req.max_tokens
            {
                used_tokens += rendered_map.estimated_tokens;
                sections.push(PackedContextSection {
                    kind: ContextSectionKind::RepositoryMap,
                    title: "Repository Map (PageRank)".to_string(),
                    body: rendered_map.rendered,
                    estimated_tokens: rendered_map.estimated_tokens,
                });
            }
        }

        PackedAgentContext {
            sections,
            total_estimated_tokens: used_tokens,
            max_token_budget: req.max_tokens,
            omitted_sections,
        }
    }
}

fn extract_diagnostic_code_windows(
    report: &BuildCheckReport,
    files: &BTreeMap<String, String>,
    radius: usize,
) -> String {
    let mut out = String::new();
    let mut seen_windows: HashSet<(String, usize)> = HashSet::new();

    let mut locations: Vec<(&str, usize, &str)> = Vec::new();
    for d in &report.diagnostics {
        if let (Some(f), Some(l)) = (d.file_path.as_deref(), d.line) {
            locations.push((f, l, d.message.as_str()));
        }
    }
    for tf in &report.test_failures {
        if let (Some(f), Some(l)) = (tf.file_path.as_deref(), tf.line) {
            locations.push((f, l, tf.failure_summary.as_str()));
        }
    }

    for (path, center_line, msg) in locations.into_iter().take(6) {
        let bucket = center_line / (radius.max(1) * 2);
        if !seen_windows.insert((path.to_string(), bucket)) {
            continue;
        }
        let Some(src) = files.get(path) else {
            continue;
        };
        let index = LineIndex::new(src);
        let start_l = center_line.saturating_sub(radius).max(1);
        let end_l = (center_line + radius).min(index.line_count());

        out.push_str(&format!("--- {path}:{center_line} ({msg}) ---\n"));
        for l in start_l..=end_l {
            if let Some(text) = index.line_text(l, src) {
                let marker = if l == center_line { ">" } else { " " };
                out.push_str(&format!("{marker}{l:4} | {text}\n"));
            }
        }
    }
    out
}

fn render_focal_symbol_bodies(
    graph: &RepoGraph,
    focal_identifiers: &HashSet<String>,
    files: &BTreeMap<String, String>,
) -> String {
    let mut out = String::new();
    let mut names: Vec<&String> = focal_identifiers.iter().collect();
    names.sort();

    for name in names {
        for def in graph.find_symbols_named(name).into_iter().take(3) {
            let Some(src) = files.get(&def.file_path) else {
                continue;
            };
            let snippet = def.span.slice_safe(src);
            out.push_str(&format!(
                "// {}:{}-{} ({})\n{}\n\n",
                def.file_path,
                def.span.start.line,
                def.span.end.line,
                def.qualified_name,
                snippet.trim_end()
            ));
        }
    }
    out
}

fn fit_text_to_token_cap(raw: &str, token_cap: usize) -> String {
    if estimate_tokens(raw) <= token_cap {
        return raw.to_string();
    }
    let lines: Vec<&str> = raw.lines().collect();
    let mut low = 0usize;
    let mut high = lines.len();
    let mut best = String::new();

    while low <= high {
        let mid = low + (high - low) / 2;
        let candidate = if mid < lines.len() {
            format!("{}\n... [truncated]", lines[..mid].join("\n"))
        } else {
            lines.join("\n")
        };
        if estimate_tokens(&candidate) <= token_cap {
            best = candidate;
            low = mid + 1;
        } else {
            if mid == 0 {
                break;
            }
            high = mid - 1;
        }
    }
    best
}
