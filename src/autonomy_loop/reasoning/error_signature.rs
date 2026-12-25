use std::collections::BTreeSet;
use std::fmt;

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Coarse-grained diagnostic taxonomy classifying runtime, compiler, network, and contract failures.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCategory {
    CompileTypeOrTrait,
    BorrowOrLifetime,
    MissingSymbolOrImport,
    CommandNonZeroExit,
    TestAssertionFailure,
    TimeoutOrDeadlock,
    IoOrPermission,
    NetworkOrHttp,
    DatabaseOrConstraint,
    ContractViolation,
    UnknownRuntime,
}

impl fmt::Display for ErrorCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::CompileTypeOrTrait => "compile_type_or_trait",
            Self::BorrowOrLifetime => "borrow_or_lifetime",
            Self::MissingSymbolOrImport => "missing_symbol_or_import",
            Self::CommandNonZeroExit => "command_nonzero_exit",
            Self::TestAssertionFailure => "test_assertion_failure",
            Self::TimeoutOrDeadlock => "timeout_or_deadlock",
            Self::IoOrPermission => "io_or_permission",
            Self::NetworkOrHttp => "network_or_http",
            Self::DatabaseOrConstraint => "database_or_constraint",
            Self::ContractViolation => "contract_violation",
            Self::UnknownRuntime => "unknown_runtime",
        };
        f.write_str(label)
    }
}

/// Canonicalized error fingerprint and shingle representation for indexing `ReflexionMemory`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorSignature {
    pub signature_hash: String,
    pub category: ErrorCategory,
    pub error_code: Option<String>,
    pub canonical_pattern: String,
    pub token_shingles: BTreeSet<String>,
}

impl ErrorSignature {
    /// Computes fuzzy similarity in `[0.0, 1.0]` between two `ErrorSignature`s, giving bonus weight
    /// to matching `category` and `error_code` on top of token/trigram Jaccard overlap.
    pub fn similarity(&self, other: &Self) -> f64 {
        if self.signature_hash == other.signature_hash {
            return 1.0;
        }
        let jaccard = if self.token_shingles.is_empty() && other.token_shingles.is_empty() {
            0.0
        } else {
            let inter = self.token_shingles.intersection(&other.token_shingles).count();
            let union = self.token_shingles.union(&other.token_shingles).count();
            if union == 0 {
                0.0
            } else {
                inter as f64 / union as f64
            }
        };

        let cat_bonus = if self.category == other.category {
            0.20
        } else {
            0.0
        };
        let code_bonus = match (&self.error_code, &other.error_code) {
            (Some(a), Some(b)) if a == b => 0.25,
            _ => 0.0,
        };
        (0.55 * jaccard + cat_bonus + code_bonus).clamp(0.0, 1.0)
    }
}

/// Canonicalizer stripping volatile runtime artifacts (timestamps, PIDs, line/col numbers, hex
/// pointers, UUIDs, ephemeral tmp paths) from diagnostic traces to produce stable `ErrorSignature`s.
#[derive(Debug, Clone)]
pub struct ErrorSignatureExtractor {
    re_uuid: Regex,
    re_hex: Regex,
    re_timestamp: Regex,
    re_line_col: Regex,
    re_tmp_path: Regex,
    re_rustc_code: Regex,
    re_http_code: Regex,
    re_numbers: Regex,
    re_whitespace: Regex,
}

impl Default for ErrorSignatureExtractor {
    fn default() -> Self {
        Self::new()
    }
}

impl ErrorSignatureExtractor {
    pub fn new() -> Self {
        Self {
            re_uuid: Regex::new(
                r"(?i)\b[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}\b",
            )
            .expect("valid uuid regex"),
            re_hex: Regex::new(r"(?i)\b0x[0-9a-f]{4,}\b").expect("valid hex regex"),
            re_timestamp: Regex::new(
                r"\b\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})?\b",
            )
            .expect("valid timestamp regex"),
            re_line_col: Regex::new(r":\d+:\d+\b").expect("valid line:col regex"),
            re_tmp_path: Regex::new(r"/(?:tmp|var/folders|home/[^\s/]+)/[^\s:]+")
                .expect("valid path regex"),
            re_rustc_code: Regex::new(r"\bE\d{4}\b").expect("valid rustc error code regex"),
            re_http_code: Regex::new(r"(?i)\b(?:http|status)\s*[:=]?\s*([45]\d{2})\b")
                .expect("valid http status regex"),
            re_numbers: Regex::new(r"\b\d{3,}\b").expect("valid numeric literal regex"),
            re_whitespace: Regex::new(r"\s+").expect("valid whitespace regex"),
        }
    }

    /// Normalizes a raw diagnostic message / stack trace into a deterministic `ErrorSignature`.
    pub fn extract(&self, raw_diagnostic: &str) -> ErrorSignature {
        let first_relevant = Self::extract_primary_window(raw_diagnostic);
        let category = Self::classify_category(&first_relevant);
        let error_code = self.detect_error_code(&first_relevant);

        let s1 = self.re_timestamp.replace_all(&first_relevant, "<TS>");
        let s2 = self.re_uuid.replace_all(&s1, "<UUID>");
        let s3 = self.re_hex.replace_all(&s2, "<HEX>");
        let s4 = self.re_line_col.replace_all(&s3, ":<LN>:<COL>");
        let s5 = self.re_tmp_path.replace_all(&s4, "<PATH>");
        let s6 = self.re_numbers.replace_all(&s5, "<NUM>");
        let collapsed = self.re_whitespace.replace_all(s6.trim(), " ");
        let canonical_pattern = collapsed.to_ascii_lowercase();

        let mut hasher = Sha256::new();
        hasher.update(category.to_string().as_bytes());
        hasher.update(b"|");
        if let Some(code) = &error_code {
            hasher.update(code.as_bytes());
        }
        hasher.update(b"|");
        hasher.update(canonical_pattern.as_bytes());
        let digest = hasher.finalize();
        let mut signature_hash = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut signature_hash, "{b:02x}");
        }

        let token_shingles = Self::build_shingles(&canonical_pattern);

        ErrorSignature {
            signature_hash,
            category,
            error_code,
            canonical_pattern,
            token_shingles,
        }
    }

    fn extract_primary_window(raw: &str) -> String {
        // Keep up to the first 6 non-empty diagnostic lines prioritizing `error`, `panic`, `failed`, `violation`.
        let non_empty: Vec<&str> = raw
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .collect();
        if non_empty.is_empty() {
            return "empty_error".to_string();
        }
        let anchor = non_empty
            .iter()
            .position(|l| {
                let low = l.to_ascii_lowercase();
                low.starts_with("error")
                    || low.contains("panicked at")
                    || low.contains("assertion")
                    || low.contains("failed")
                    || low.contains("timed out")
                    || low.contains("sqlite")
                    || low.contains("violation")
            })
            .unwrap_or(0);
        let end = (anchor + 5).min(non_empty.len());
        non_empty[anchor..end].join(" | ")
    }

    fn classify_category(window: &str) -> ErrorCategory {
        let low = window.to_ascii_lowercase();
        if low.contains("borrow")
            || low.contains("lifetime")
            || low.contains("moved value")
            || low.contains("e0382")
            || low.contains("e0502")
            || low.contains("e0597")
        {
            ErrorCategory::BorrowOrLifetime
        } else if low.contains("unresolved import")
            || low.contains("cannot find")
            || low.contains("not found in this scope")
            || low.contains("e0432")
            || low.contains("e0425")
        {
            ErrorCategory::MissingSymbolOrImport
        } else if low.contains("trait bound")
            || low.contains("mismatched types")
            || low.contains("e0277")
            || low.contains("e0308")
        {
            ErrorCategory::CompileTypeOrTrait
        } else if low.contains("timed out")
            || low.contains("timeout")
            || low.contains("deadlock")
            || low.contains("lock contention")
        {
            ErrorCategory::TimeoutOrDeadlock
        } else if low.contains("sqlite")
            || low.contains("unique constraint")
            || low.contains("foreign key")
            || low.contains("database is locked")
        {
            ErrorCategory::DatabaseOrConstraint
        } else if low.contains("http")
            || low.contains("connection refused")
            || low.contains("status 429")
            || low.contains("status 50")
            || low.contains("dns")
        {
            ErrorCategory::NetworkOrHttp
        } else if low.contains("permission denied")
            || low.contains("no such file or directory")
            || low.contains("os error")
        {
            ErrorCategory::IoOrPermission
        } else if low.contains("assertion") || low.contains("test result: failed") {
            ErrorCategory::TestAssertionFailure
        } else if low.contains("precondition")
            || low.contains("postcondition")
            || low.contains("invariant")
            || low.contains("contract")
        {
            ErrorCategory::ContractViolation
        } else if low.contains("exited with code") || low.contains("exit status") {
            ErrorCategory::CommandNonZeroExit
        } else {
            ErrorCategory::UnknownRuntime
        }
    }

    fn detect_error_code(&self, window: &str) -> Option<String> {
        if let Some(m) = self.re_rustc_code.find(window) {
            return Some(m.as_str().to_string());
        }
        if let Some(caps) = self.re_http_code.captures(window)
            && let Some(code) = caps.get(1)
        {
            return Some(format!("HTTP_{}", code.as_str()));
        }
        None
    }

    fn build_shingles(canonical: &str) -> BTreeSet<String> {
        let words: Vec<&str> = canonical
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_' && c != '<' && c != '>')
            .filter(|w| w.len() >= 2)
            .collect();
        let mut shingles = BTreeSet::new();
        for w in &words {
            shingles.insert((*w).to_string());
        }
        for pair in words.windows(2) {
            shingles.insert(format!("{} {}", pair[0], pair[1]));
        }
        shingles
    }
}
