use std::collections::HashSet;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagTool {
    CargoRustc,
    Pytest,
    TypeScriptTsc,
    GoTest,
    Eslint,
    Lsp,
}

impl DiagTool {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CargoRustc => "cargo/rustc",
            Self::Pytest => "pytest",
            Self::TypeScriptTsc => "tsc",
            Self::GoTest => "go-test",
            Self::Eslint => "eslint",
            Self::Lsp => "lsp",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagLevel {
    Error,
    Warning,
    Info,
    Hint,
}

impl DiagLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warning => "warning",
            Self::Info => "info",
            Self::Hint => "hint",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplacementEdit {
    pub file_path: String,
    pub start_line: usize,
    pub start_col: usize,
    pub end_line: usize,
    pub end_col: usize,
    pub replacement: String,
    pub applicability: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredDiagnostic {
    pub tool: DiagTool,
    pub level: DiagLevel,
    pub code: Option<String>,
    pub message: String,
    pub file_path: Option<String>,
    pub line: Option<usize>,
    pub column: Option<usize>,
    pub end_line: Option<usize>,
    pub end_column: Option<usize>,
    pub notes: Vec<String>,
    pub suggestions: Vec<ReplacementEdit>,
    pub rendered_snippet: Option<String>,
}

impl StructuredDiagnostic {
    pub fn fingerprint(&self) -> String {
        format!(
            "{}:{}:{}:{:?}:{:?}:{}",
            self.tool.as_str(),
            self.level.as_str(),
            self.file_path.as_deref().unwrap_or(""),
            self.line,
            self.code,
            self.message.trim()
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedTestFailure {
    pub tool: DiagTool,
    pub suite_or_package: Option<String>,
    pub test_name: String,
    pub file_path: Option<String>,
    pub line: Option<usize>,
    pub failure_summary: String,
    pub details: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCheckReport {
    pub tool: DiagTool,
    pub diagnostics: Vec<StructuredDiagnostic>,
    pub test_failures: Vec<ParsedTestFailure>,
    pub passed_tests: usize,
    pub failed_tests: usize,
}

impl BuildCheckReport {
    pub fn empty(tool: DiagTool) -> Self {
        Self {
            tool,
            diagnostics: Vec::new(),
            test_failures: Vec::new(),
            passed_tests: 0,
            failed_tests: 0,
        }
    }

    pub fn error_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.level == DiagLevel::Error)
            .count()
    }

    pub fn warning_count(&self) -> usize {
        self.diagnostics
            .iter()
            .filter(|d| d.level == DiagLevel::Warning)
            .count()
    }

    pub fn is_clean(&self) -> bool {
        self.error_count() == 0 && self.failed_tests == 0 && self.test_failures.is_empty()
    }

    /// Deduplicates identical compiler diagnostics (e.g. emitted for both `--lib` and `--tests`)
    /// and sorts errors ahead of warnings, then by `(file_path, line, column)`.
    pub fn deduplicate_and_sort(&mut self) {
        let mut seen = HashSet::new();
        self.diagnostics.retain(|d| seen.insert(d.fingerprint()));
        self.diagnostics.sort_by(|a, b| {
            a.level
                .cmp(&b.level)
                .then_with(|| a.file_path.cmp(&b.file_path))
                .then_with(|| a.line.cmp(&b.line))
                .then_with(|| a.column.cmp(&b.column))
        });
    }

    /// Renders a compact, token-efficient summary suitable for feeding back into an autonomous coding loop.
    pub fn format_for_agent_prompt(&self, max_items: usize) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "[{}] errors={} warnings={} tests_passed={} tests_failed={}\n",
            self.tool.as_str(),
            self.error_count(),
            self.warning_count(),
            self.passed_tests,
            self.failed_tests
        ));

        for (idx, d) in self.diagnostics.iter().take(max_items).enumerate() {
            let loc = match (&d.file_path, d.line, d.column) {
                (Some(f), Some(l), Some(c)) => format!("{f}:{l}:{c}"),
                (Some(f), Some(l), None) => format!("{f}:{l}"),
                (Some(f), None, _) => f.clone(),
                _ => "<unknown>".to_string(),
            };
            let code_str = d
                .code
                .as_deref()
                .map(|c| format!("[{c}]"))
                .unwrap_or_default();
            out.push_str(&format!(
                "{}. {}{} at {}: {}\n",
                idx + 1,
                d.level.as_str().to_ascii_uppercase(),
                code_str,
                loc,
                d.message
            ));
            for note in d.notes.iter().take(3) {
                out.push_str(&format!("   note: {note}\n"));
            }
            for sug in d.suggestions.iter().take(2) {
                out.push_str(&format!(
                    "   fix ({}:{}-{}): `{}`\n",
                    sug.file_path, sug.start_line, sug.end_line, sug.replacement
                ));
            }
        }

        let rem_diags = self.diagnostics.len().saturating_sub(max_items);
        if rem_diags > 0 {
            out.push_str(&format!("... and {rem_diags} more diagnostics omitted.\n"));
        }

        for tf in self.test_failures.iter().take(max_items) {
            let loc = match (&tf.file_path, tf.line) {
                (Some(f), Some(l)) => format!(" ({f}:{l})"),
                (Some(f), None) => format!(" ({f})"),
                _ => String::new(),
            };
            out.push_str(&format!(
                "FAIL {}{}: {}\n",
                tf.test_name, loc, tf.failure_summary
            ));
        }

        out
    }
}
