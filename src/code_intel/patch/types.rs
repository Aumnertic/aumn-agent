use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PatchDialect {
    Auto,
    UnifiedDiff,
    SearchReplace,
    V4aPatch,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileEditKind {
    Modify,
    Create,
    Delete,
    Rename { to_path: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffLine {
    Context(String),
    Remove(String),
    Add(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnifiedHunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub section_header: Option<String>,
    pub lines: Vec<DiffLine>,
    pub no_newline_at_eof: bool,
}

impl UnifiedHunk {
    pub fn search_lines(&self) -> Vec<String> {
        self.lines
            .iter()
            .filter_map(|l| match l {
                DiffLine::Context(s) | DiffLine::Remove(s) => Some(s.clone()),
                DiffLine::Add(_) => None,
            })
            .collect()
    }

    pub fn replace_lines(&self) -> Vec<String> {
        self.lines
            .iter()
            .filter_map(|l| match l {
                DiffLine::Context(s) | DiffLine::Add(s) => Some(s.clone()),
                DiffLine::Remove(_) => None,
            })
            .collect()
    }

    /// Synthesizes the inverse hunk swapping additions and removals.
    pub fn invert(&self) -> Self {
        let lines = self
            .lines
            .iter()
            .map(|l| match l {
                DiffLine::Context(s) => DiffLine::Context(s.clone()),
                DiffLine::Remove(s) => DiffLine::Add(s.clone()),
                DiffLine::Add(s) => DiffLine::Remove(s.clone()),
            })
            .collect();
        Self {
            old_start: self.new_start,
            old_count: self.new_count,
            new_start: self.old_start,
            new_count: self.old_count,
            section_header: self.section_header.clone(),
            lines,
            no_newline_at_eof: self.no_newline_at_eof,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchReplaceBlock {
    pub search_lines: Vec<String>,
    pub replace_lines: Vec<String>,
    /// Optional 1-indexed line hint from unified diff header or `[line: N]` annotation.
    pub line_hint: Option<usize>,
    pub section_header: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilePatchSpec {
    pub file_path: String,
    pub kind: FileEditKind,
    pub blocks: Vec<SearchReplaceBlock>,
}

impl FilePatchSpec {
    pub fn modify(file_path: impl Into<String>, blocks: Vec<SearchReplaceBlock>) -> Self {
        Self {
            file_path: file_path.into(),
            kind: FileEditKind::Modify,
            blocks,
        }
    }

    pub fn create(file_path: impl Into<String>, lines: Vec<String>) -> Self {
        Self {
            file_path: file_path.into(),
            kind: FileEditKind::Create,
            blocks: vec![SearchReplaceBlock {
                search_lines: Vec::new(),
                replace_lines: lines,
                line_hint: Some(1),
                section_header: None,
            }],
        }
    }

    pub fn delete(file_path: impl Into<String>) -> Self {
        Self {
            file_path: file_path.into(),
            kind: FileEditKind::Delete,
            blocks: Vec::new(),
        }
    }
}

/// 4-tier matching cascade hierarchy ordered from strictest to most permissive.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchLevel {
    Exact,
    LineTrimmed,
    IndentNormalized,
    FuzzyMyers,
}

impl MatchLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exact => "exact",
            Self::LineTrimmed => "line_trimmed",
            Self::IndentNormalized => "indent_normalized",
            Self::FuzzyMyers => "fuzzy_myers",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MatchResolution {
    /// 0-indexed inclusive start line in the original buffer.
    pub start_line_0: usize,
    /// 0-indexed exclusive end line in the original buffer.
    pub end_line_0: usize,
    pub level: MatchLevel,
    pub similarity: f64,
    pub projected_replacement: Vec<String>,
}

impl MatchResolution {
    pub fn one_indexed_range(&self) -> (usize, usize) {
        (self.start_line_0 + 1, self.end_line_0)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CascadeConfig {
    pub enable_fuzzy: bool,
    pub min_fuzzy_similarity: f64,
    /// Minimum required gap between the top-1 and top-2 non-overlapping fuzzy candidates.
    pub ambiguity_margin: f64,
    /// Radius in lines around `line_hint` where exact/trimmed ties can be disambiguated.
    pub hint_disambiguation_radius: usize,
    /// Maximum file line count for full-file fuzzy scan when no `line_hint` is provided.
    pub max_unhinted_fuzzy_lines: usize,
    /// Radius around `line_hint` scanned during fuzzy search on large files.
    pub hinted_fuzzy_window_radius: usize,
}

impl Default for CascadeConfig {
    fn default() -> Self {
        Self {
            enable_fuzzy: true,
            min_fuzzy_similarity: 0.82,
            ambiguity_margin: 0.04,
            hint_disambiguation_radius: 24,
            max_unhinted_fuzzy_lines: 2_500,
            hinted_fuzzy_window_radius: 250,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PatchFailureReason {
    TargetFileNotFound {
        path: String,
    },
    TargetFileAlreadyExists {
        path: String,
    },
    PathEscapeRejected {
        path: String,
    },
    MalformedPatch {
        message: String,
    },
    NoMatchFound {
        path: String,
        block_index: usize,
        snippet_preview: String,
        best_similarity: f64,
        nearest_line_1: Option<usize>,
    },
    AmbiguousMatch {
        path: String,
        block_index: usize,
        level: MatchLevel,
        candidate_lines_1: Vec<usize>,
        top_scores: Vec<f64>,
    },
    OverlappingHunks {
        path: String,
        first_range_1: (usize, usize),
        second_range_1: (usize, usize),
    },
    PreImageHashMismatch {
        path: String,
        expected_sha256: String,
        actual_sha256: String,
    },
    IoFailure {
        path: String,
        message: String,
    },
}

impl std::fmt::Display for PatchFailureReason {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TargetFileNotFound { path } => write!(f, "target file not found: `{path}`"),
            Self::TargetFileAlreadyExists { path } => {
                write!(f, "target file already exists: `{path}`")
            }
            Self::PathEscapeRejected { path } => {
                write!(f, "rejected path escaping workspace root: `{path}`")
            }
            Self::MalformedPatch { message } => write!(f, "malformed patch: {message}"),
            Self::NoMatchFound {
                path,
                block_index,
                snippet_preview,
                best_similarity,
                nearest_line_1,
            } => write!(
                f,
                "no match for block #{block_index} in `{path}` (best similarity {:.3} near line {:?}): `{snippet_preview}`",
                best_similarity, nearest_line_1
            ),
            Self::AmbiguousMatch {
                path,
                block_index,
                level,
                candidate_lines_1,
                ..
            } => write!(
                f,
                "ambiguous {} match for block #{block_index} in `{path}` at lines {:?}",
                level.as_str(),
                candidate_lines_1
            ),
            Self::OverlappingHunks {
                path,
                first_range_1,
                second_range_1,
            } => write!(
                f,
                "overlapping hunks in `{path}`: {:?} overlaps {:?}",
                first_range_1, second_range_1
            ),
            Self::PreImageHashMismatch {
                path,
                expected_sha256,
                actual_sha256,
            } => write!(
                f,
                "concurrent modification detected on `{path}` (expected {expected_sha256}, found {actual_sha256})"
            ),
            Self::IoFailure { path, message } => write!(f, "I/O error on `{path}`: {message}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AppliedFileReceipt {
    pub file_path: String,
    pub kind: FileEditKind,
    pub before_sha256: Option<String>,
    pub after_sha256: Option<String>,
    pub resolutions: Vec<MatchResolution>,
    pub unified_diff_preview: String,
    pub lines_added: usize,
    pub lines_removed: usize,
}
