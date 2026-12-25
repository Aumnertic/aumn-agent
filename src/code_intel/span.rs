use std::cmp::{max, min};
use std::fmt;
use std::path::Path;

use serde::{Deserialize, Serialize};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum CodeIntelError {
    #[error("I/O error on `{path}`: {message}")]
    Io { path: String, message: String },
    #[error("unsupported or unrecognized language for `{path}`")]
    UnsupportedLanguage { path: String },
    #[error("parse error in `{path}` at line {line}: {message}")]
    Parse { path: String, line: usize, message: String },
    #[error("invalid span [{start}..{end}] for buffer of length {len}")]
    InvalidSpan { start: usize, end: usize, len: usize },
    #[error("patch error: {0}")]
    Patch(String),
    #[error("LSP error: {0}")]
    Lsp(String),
    #[error("workbench error: {0}")]
    Workbench(String),
}

pub type CodeIntelResult<T> = Result<T, CodeIntelError>;

/// Supported programming and markup languages for structural indexing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Rust,
    Python,
    TypeScript,
    JavaScript,
    Go,
    Java,
    C,
    Cpp,
    Sql,
    Markdown,
    Toml,
    Unknown,
}

impl Language {
    pub fn from_path(path: &Path) -> Self {
        if let Some(ext) = path.extension().and_then(|e| e.to_str()) {
            let lang = Self::from_extension(ext);
            if lang != Self::Unknown {
                return lang;
            }
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            let lower = name.to_ascii_lowercase();
            if lower == "cargo.toml" || lower == "pyproject.toml" {
                return Self::Toml;
            }
            if lower.starts_with("readme") && !lower.contains('.') {
                return Self::Markdown;
            }
        }
        Self::Unknown
    }

    pub fn from_path_and_content(path: &Path, content: &str) -> Self {
        let by_path = Self::from_path(path);
        if by_path != Self::Unknown {
            if by_path == Self::C
                && path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("h"))
                && looks_like_cpp_header(content)
            {
                return Self::Cpp;
            }
            return by_path;
        }
        if let Some(first_line) = content.lines().next()
            && first_line.starts_with("#!")
        {
            return Self::from_shebang(first_line);
        }
        Self::Unknown
    }

    pub fn from_extension(ext: &str) -> Self {
        match ext.to_ascii_lowercase().as_str() {
            "rs" => Self::Rust,
            "py" | "pyi" | "pyw" => Self::Python,
            "ts" | "tsx" | "mts" | "cts" => Self::TypeScript,
            "js" | "jsx" | "mjs" | "cjs" => Self::JavaScript,
            "go" => Self::Go,
            "java" => Self::Java,
            "c" | "h" => Self::C,
            "cpp" | "cc" | "cxx" | "hpp" | "hh" | "hxx" | "ipp" => Self::Cpp,
            "sql" | "ddl" => Self::Sql,
            "md" | "markdown" | "mdx" => Self::Markdown,
            "toml" => Self::Toml,
            _ => Self::Unknown,
        }
    }

    pub fn from_shebang(line: &str) -> Self {
        let lower = line.to_ascii_lowercase();
        if lower.contains("python") {
            Self::Python
        } else if lower.contains("deno") || lower.contains("ts-node") || lower.contains("tsx") {
            Self::TypeScript
        } else if lower.contains("node") || lower.contains("bun") {
            Self::JavaScript
        } else if lower.contains("rust-script") {
            Self::Rust
        } else {
            Self::Unknown
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Rust => "rust",
            Self::Python => "python",
            Self::TypeScript => "typescript",
            Self::JavaScript => "javascript",
            Self::Go => "go",
            Self::Java => "java",
            Self::C => "c",
            Self::Cpp => "cpp",
            Self::Sql => "sql",
            Self::Markdown => "markdown",
            Self::Toml => "toml",
            Self::Unknown => "unknown",
        }
    }

    pub fn is_code_language(self) -> bool {
        !matches!(self, Self::Markdown | Self::Toml | Self::Unknown)
    }

    pub fn is_indentation_scoped(self) -> bool {
        matches!(self, Self::Python)
    }
}

impl fmt::Display for Language {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

fn looks_like_cpp_header(content: &str) -> bool {
    content.lines().take(200).any(|line| {
        let t = line.trim_start();
        t.starts_with("namespace ")
            || t.starts_with("template<")
            || t.starts_with("template <")
            || t.starts_with("class ")
            || t.contains("std::")
            || matches!(t, "public:" | "private:" | "protected:")
    })
}

/// 1-indexed line and UTF-8 character column coordinate.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct LineCol {
    pub line: usize,
    pub col: usize,
}

impl LineCol {
    pub const fn new(line: usize, col: usize) -> Self {
        Self { line, col }
    }
}

impl Default for LineCol {
    fn default() -> Self {
        Self { line: 1, col: 1 }
    }
}

impl fmt::Display for LineCol {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.line, self.col)
    }
}

/// Byte and line/column range within a source buffer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct TextSpan {
    pub start_byte: usize,
    pub end_byte: usize,
    pub start: LineCol,
    pub end: LineCol,
}

impl TextSpan {
    pub fn contains_byte(&self, byte_pos: usize) -> bool {
        byte_pos >= self.start_byte && byte_pos <= self.end_byte
    }

    pub fn contains_line(&self, line: usize) -> bool {
        line >= self.start.line && line <= self.end.line
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.start_byte < other.end_byte && other.start_byte < self.end_byte
    }

    pub fn line_span_len(&self) -> usize {
        self.end.line.saturating_sub(self.start.line) + 1
    }

    pub fn merge(&self, other: &Self) -> Self {
        let (start_byte, start) = if self.start_byte <= other.start_byte {
            (self.start_byte, self.start)
        } else {
            (other.start_byte, other.start)
        };
        let (end_byte, end) = if self.end_byte >= other.end_byte {
            (self.end_byte, self.end)
        } else {
            (other.end_byte, other.end)
        };
        Self { start_byte, end_byte, start, end }
    }

    /// Safely slices `source` snapping to valid UTF-8 character boundaries.
    pub fn slice_safe<'a>(&self, source: &'a str) -> &'a str {
        let len = source.len();
        let mut s = min(self.start_byte, len);
        let mut e = min(max(self.end_byte, s), len);
        while s > 0 && !source.is_char_boundary(s) {
            s -= 1;
        }
        while e < len && !source.is_char_boundary(e) {
            e += 1;
        }
        &source[s..e]
    }
}

/// Fast `O(log N)` byte-offset to 1-indexed `(line, col)` mapper.
#[derive(Debug, Clone)]
pub struct LineIndex {
    line_starts: Vec<usize>,
    source_len: usize,
}

impl LineIndex {
    pub fn new(source: &str) -> Self {
        let mut line_starts = Vec::with_capacity(source.len() / 32 + 2);
        line_starts.push(0);
        for (idx, b) in source.bytes().enumerate() {
            if b == b'\n' {
                line_starts.push(idx + 1);
            }
        }
        Self { line_starts, source_len: source.len() }
    }

    pub fn line_count(&self) -> usize {
        self.line_starts.len()
    }

    pub fn line_col(&self, byte_offset: usize, source: &str) -> LineCol {
        let clamped = min(byte_offset, self.source_len);
        let line_idx = match self.line_starts.binary_search(&clamped) {
            Ok(exact) => exact,
            Err(insert_pos) => insert_pos.saturating_sub(1),
        };
        let line_start = self.line_starts[line_idx];
        let mut safe_end = min(clamped, source.len());
        while safe_end > line_start && !source.is_char_boundary(safe_end) {
            safe_end -= 1;
        }
        let col = source[line_start..safe_end].chars().count() + 1;
        LineCol::new(line_idx + 1, col)
    }

    pub fn byte_offset(&self, line: usize, col: usize, source: &str) -> Option<usize> {
        if line == 0 || line > self.line_starts.len() {
            return None;
        }
        let start = self.line_starts[line - 1];
        let end = self.line_starts.get(line).copied().unwrap_or(self.source_len);
        let slice = &source[start..min(end, source.len())];
        let target_chars = col.saturating_sub(1);
        for (char_idx, (byte_rel, _)) in slice.char_indices().enumerate() {
            if char_idx == target_chars {
                return Some(start + byte_rel);
            }
        }
        Some(min(end, source.len()))
    }

    pub fn span(&self, start_byte: usize, end_byte: usize, source: &str) -> TextSpan {
        let s = min(start_byte, self.source_len);
        let e = min(max(end_byte, s), self.source_len);
        TextSpan {
            start_byte: s,
            end_byte: e,
            start: self.line_col(s, source),
            end: self.line_col(e, source),
        }
    }

    pub fn line_text<'a>(&self, line: usize, source: &'a str) -> Option<&'a str> {
        if line == 0 || line > self.line_starts.len() {
            return None;
        }
        let start = self.line_starts[line - 1];
        let end = min(self.line_starts.get(line).copied().unwrap_or(self.source_len), source.len());
        Some(source[start..end].trim_end_matches(['\r', '\n']))
    }
}
