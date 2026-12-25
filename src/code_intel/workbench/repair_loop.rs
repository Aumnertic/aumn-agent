use std::collections::{BTreeMap, HashMap, HashSet};

use serde::{Deserialize, Serialize};

use crate::code_intel::dep_graph::RepoGraph;
use crate::code_intel::lsp::{BuildCheckReport, DiagLevel, ReplacementEdit, StructuredDiagnostic};
use crate::code_intel::patch::{FilePatchSpec, SearchReplaceBlock};
use crate::code_intel::types::{FileOutline, LineIndex, SymbolId};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairTarget {
    pub file_path: String,
    pub line: usize,
    pub enclosing_symbol: Option<String>,
    pub enclosing_symbol_id: Option<SymbolId>,
    pub diagnostic_codes: Vec<String>,
    pub error_messages: Vec<String>,
    pub related_callees: Vec<String>,
    pub has_machine_applicable_fix: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RepairIterationRecord {
    pub iteration: usize,
    pub patch_fingerprint: String,
    pub error_fingerprints: Vec<String>,
    pub total_errors: usize,
    pub failed_tests: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LoopHealthStatus {
    MakingProgress,
    StalledSameErrors { consecutive_turns: usize },
    OscillatingPatchCycle { previous_iteration: usize },
    ErrorRegression { previous_errors: usize, current_errors: usize },
}

/// Correlates compiler/test errors with [`RepoGraph`] symbols, synthesizes deterministic autofix
/// patches from machine-applicable compiler suggestions, and detects SWE-agent edit oscillation loops.
#[derive(Debug, Clone, Default)]
pub struct DiagnosticRepairPlanner {
    history: Vec<RepairIterationRecord>,
}

impl DiagnosticRepairPlanner {
    pub fn new() -> Self {
        Self {
            history: Vec::new(),
        }
    }

    pub fn history(&self) -> &[RepairIterationRecord] {
        &self.history
    }

    /// Maps diagnostics in `report` onto enclosing symbols and their direct callees in `graph`.
    pub fn build_repair_targets(
        &self,
        report: &BuildCheckReport,
        graph: &RepoGraph,
    ) -> Vec<RepairTarget> {
        let mut grouped: BTreeMap<(String, usize), Vec<&StructuredDiagnostic>> = BTreeMap::new();
        for diag in &report.diagnostics {
            if diag.level != DiagLevel::Error {
                continue;
            }
            if let Some(path) = &diag.file_path {
                let line = diag.line.unwrap_or(1);
                grouped.entry((path.clone(), line)).or_default().push(diag);
            }
        }

        let mut targets = Vec::new();
        for ((file_path, line), diags) in grouped {
            let enclosing_def = graph
                .symbols_in_file(&file_path)
                .into_iter()
                .filter(|d| d.span.contains_line(line))
                .min_by_key(|d| d.span.line_span_len());

            let related_callees: Vec<String> = enclosing_def
                .map(|def| {
                    graph
                        .callees_of(def.id)
                        .into_iter()
                        .take(8)
                        .map(|c| format!("{} ({})", c.qualified_name, c.file_path))
                        .collect()
                })
                .unwrap_or_default();

            let mut diagnostic_codes = Vec::new();
            let mut error_messages = Vec::new();
            let mut has_machine_fix = false;

            for d in diags {
                if let Some(code) = &d.code
                    && !diagnostic_codes.contains(code)
                {
                    diagnostic_codes.push(code.clone());
                }
                error_messages.push(d.message.clone());
                if d.suggestions
                    .iter()
                    .any(|s| s.applicability.as_deref() == Some("MachineApplicable"))
                {
                    has_machine_fix = true;
                }
            }

            targets.push(RepairTarget {
                file_path,
                line,
                enclosing_symbol: enclosing_def.map(|d| d.qualified_name.clone()),
                enclosing_symbol_id: enclosing_def.map(|d| d.id),
                diagnostic_codes,
                error_messages,
                related_callees,
                has_machine_applicable_fix: has_machine_fix,
            });
        }
        targets
    }

    /// Converts non-overlapping `MachineApplicable` compiler suggestions (e.g. from `rustc` or `eslint`)
    /// into [`FilePatchSpec`] blocks ready for [`crate::code_intel::patch::AtomicEditTransaction`].
    pub fn synthesize_machine_applicable_patches(
        &self,
        report: &BuildCheckReport,
        file_contents: &BTreeMap<String, String>,
    ) -> Vec<FilePatchSpec> {
        let mut edits_by_file: HashMap<String, Vec<&ReplacementEdit>> = HashMap::new();
        for diag in &report.diagnostics {
            for sug in &diag.suggestions {
                if sug.applicability.as_deref() == Some("MachineApplicable") {
                    edits_by_file
                        .entry(sug.file_path.clone())
                        .or_default()
                        .push(sug);
                }
            }
        }

        let mut specs = Vec::new();
        let mut sorted_files: Vec<String> = edits_by_file.keys().cloned().collect();
        sorted_files.sort();

        for path in sorted_files {
            let Some(source) = file_contents.get(&path) else {
                continue;
            };
            let index = LineIndex::new(source);
            let mut edits = edits_by_file.remove(&path).unwrap_or_default();
            edits.sort_by_key(|e| (e.start_line, e.start_col, e.end_line, e.end_col));

            // Group edits by affected line spans so multiple edits on different lines don't collide.
            let mut blocks = Vec::new();
            let mut last_touched_line = 0usize;

            for edit in edits {
                if edit.start_line == 0 || edit.start_line <= last_touched_line {
                    continue;
                }
                let Some(start_byte) = index.byte_offset(edit.start_line, edit.start_col, source)
                else {
                    continue;
                };
                let Some(end_byte) = index.byte_offset(edit.end_line, edit.end_col, source) else {
                    continue;
                };
                if end_byte < start_byte || end_byte > source.len() {
                    continue;
                }

                let mut orig_lines = Vec::new();
                for l in edit.start_line..=edit.end_line {
                    if let Some(lt) = index.line_text(l, source) {
                        orig_lines.push(lt.to_string());
                    }
                }
                if orig_lines.is_empty() {
                    continue;
                }

                let line_start_byte = index
                    .byte_offset(edit.start_line, 1, source)
                    .unwrap_or(start_byte);
                let last_line_text = index.line_text(edit.end_line, source).unwrap_or("");
                let line_end_byte = index
                    .byte_offset(edit.end_line, last_line_text.chars().count() + 1, source)
                    .unwrap_or(end_byte);

                if start_byte < line_start_byte || end_byte > line_end_byte {
                    continue;
                }

                let mut spliced = String::new();
                spliced.push_str(&source[line_start_byte..start_byte]);
                spliced.push_str(&edit.replacement);
                spliced.push_str(&source[end_byte..line_end_byte]);

                let replace_lines: Vec<String> = spliced.split('\n').map(str::to_string).collect();
                blocks.push(SearchReplaceBlock {
                    search_lines: orig_lines,
                    replace_lines,
                    line_hint: Some(edit.start_line),
                    section_header: edit.message.clone(),
                });
                last_touched_line = edit.end_line;
            }

            if !blocks.is_empty() {
                specs.push(FilePatchSpec::modify(path, blocks));
            }
        }

        specs
    }

    /// Records a repair loop iteration and classifies convergence vs oscillation/stalling.
    pub fn record_iteration_and_assess(
        &mut self,
        applied_patch_diff: &str,
        report: &BuildCheckReport,
    ) -> LoopHealthStatus {
        let patch_fp = FileOutline::compute_sha256(applied_patch_diff.trim());
        let mut error_fps: Vec<String> = report
            .diagnostics
            .iter()
            .filter(|d| d.level == DiagLevel::Error)
            .map(StructuredDiagnostic::fingerprint)
            .collect();
        for tf in &report.test_failures {
            error_fps.push(format!("test:{}:{}", tf.test_name, tf.failure_summary));
        }
        error_fps.sort();
        error_fps.dedup();

        let current_errors = report.error_count() + report.failed_tests;
        let iteration = self.history.len() + 1;

        // 1. Check exact patch cycle oscillation (re-applying an identical diff seen earlier).
        if !applied_patch_diff.trim().is_empty()
            && let Some(prev) = self
                .history
                .iter()
                .find(|h| h.patch_fingerprint == patch_fp)
        {
            let prev_iter = prev.iteration;
            self.history.push(RepairIterationRecord {
                iteration,
                patch_fingerprint: patch_fp,
                error_fingerprints: error_fps,
                total_errors: current_errors,
                failed_tests: report.failed_tests,
            });
            return LoopHealthStatus::OscillatingPatchCycle {
                previous_iteration: prev_iter,
            };
        }

        // 2. Check consecutive turns stalled on the exact same error fingerprint set.
        let mut stalled_turns = 0usize;
        for prev in self.history.iter().rev() {
            if !error_fps.is_empty() && prev.error_fingerprints == error_fps {
                stalled_turns += 1;
            } else {
                break;
            }
        }

        let prev_total_opt = self.history.last().map(|h| h.total_errors);
        self.history.push(RepairIterationRecord {
            iteration,
            patch_fingerprint: patch_fp,
            error_fingerprints: error_fps,
            total_errors: current_errors,
            failed_tests: report.failed_tests,
        });

        if stalled_turns >= 1 {
            return LoopHealthStatus::StalledSameErrors {
                consecutive_turns: stalled_turns + 1,
            };
        }

        if let Some(prev_errors) = prev_total_opt
            && current_errors > prev_errors
        {
            return LoopHealthStatus::ErrorRegression {
                previous_errors: prev_errors,
                current_errors,
            };
        }

        let _ = HashSet::<String>::new();
        LoopHealthStatus::MakingProgress
    }
}
