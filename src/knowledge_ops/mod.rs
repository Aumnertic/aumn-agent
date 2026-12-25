#![forbid(unsafe_code)]

//! Knowledge Operations (`knowledge_ops`):
//! - Iterative Deep Research Engine (`research`)
//! - Second-Brain PKM & FSRS Spaced-Repetition Engine
//! - DevOps & Server Incident Autopilot
//! - Executive Assistant & Personal LifeOS Intelligence

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

pub mod incident;
pub mod lifeos;
pub mod pkm;
pub mod research;

/// Unified result alias for Knowledge Operations subsystems.
pub type KnowledgeOpsResult<T> = Result<T, KnowledgeOpsError>;

/// Structured domain error across Knowledge Operations engines.
#[derive(Debug, Error)]
pub enum KnowledgeOpsError {
    #[error("invalid configuration for `{field}`: {reason}")]
    InvalidConfig { field: &'static str, reason: String },

    #[error("entity not found: {kind} `{id}`")]
    NotFound { kind: &'static str, id: String },

    #[error("cycle or structural invariant violation: {0}")]
    GraphInvariant(String),

    #[error("budget exhausted ({resource}: used {used}, limit {limit})")]
    BudgetExhausted {
        resource: &'static str,
        used: usize,
        limit: usize,
    },

    #[error("grounding verification failed with {violations} unverified claims")]
    GroundingFailed { violations: usize },

    #[error("parse error in {context}: {details}")]
    Parse {
        context: &'static str,
        details: String,
    },

    #[error("persistence error: {0}")]
    Storage(String),

    #[error("provider execution error: {0}")]
    Provider(String),
}

impl From<rusqlite::Error> for KnowledgeOpsError {
    fn from(err: rusqlite::Error) -> Self {
        Self::Storage(err.to_string())
    }
}

impl From<serde_json::Error> for KnowledgeOpsError {
    fn from(err: serde_json::Error) -> Self {
        Self::Parse {
            context: "json",
            details: err.to_string(),
        }
    }
}

/// UTF-8 safe byte span within an immutable source document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TextSpan {
    pub start_byte: usize,
    pub end_byte: usize,
}

impl TextSpan {
    pub fn new(start_byte: usize, end_byte: usize) -> Self {
        let (s, e) = if start_byte <= end_byte {
            (start_byte, end_byte)
        } else {
            (end_byte, start_byte)
        };
        Self {
            start_byte: s,
            end_byte: e,
        }
    }

    pub fn len(&self) -> usize {
        self.end_byte.saturating_sub(self.start_byte)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Safely slices `text` if both endpoints fall on valid UTF-8 character boundaries.
    pub fn slice<'a>(&self, text: &'a str) -> Option<&'a str> {
        if self.end_byte <= text.len()
            && text.is_char_boundary(self.start_byte)
            && text.is_char_boundary(self.end_byte)
        {
            Some(&text[self.start_byte..self.end_byte])
        } else {
            None
        }
    }

    pub fn overlaps(&self, other: &Self) -> bool {
        self.start_byte < other.end_byte && other.start_byte < self.end_byte
    }
}

/// Computes a deterministic hex SHA-256 digest truncated to `hex_chars` characters.
pub fn deterministic_digest_hex(input: &str, hex_chars: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(input.as_bytes());
    let digest = hasher.finalize();
    let mut out = String::with_capacity(64);
    for byte in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{byte:02x}");
    }
    let cap = hex_chars.min(out.len());
    out.truncate(cap);
    out
}

/// UTF-8 character-boundary safe truncation with ellipsis suffix when truncated.
pub fn safe_truncate_utf8(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    let mut count = 0usize;
    for (byte_idx, _) in text.char_indices() {
        if count == max_chars {
            let mut s = text[..byte_idx].trim_end().to_string();
            s.push('…');
            return s;
        }
        count += 1;
    }
    text.to_string()
}

/// Normalizes text into lowercase alphanumeric content tokens, filtering common English stopwords.
pub fn tokenize_content_terms(text: &str) -> Vec<String> {
    const STOPWORDS: &[&str] = &[
        "a", "an", "and", "are", "as", "at", "be", "been", "by", "for", "from", "had", "has",
        "have", "he", "her", "his", "how", "in", "into", "is", "it", "its", "of", "on", "or",
        "our", "she", "that", "the", "their", "them", "there", "these", "they", "this", "to",
        "was", "we", "were", "what", "when", "where", "which", "who", "why", "will", "with",
        "would",
    ];
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in text.chars() {
        if ch.is_alphanumeric() || ch == '_' {
            for lower in ch.to_lowercase() {
                current.push(lower);
            }
        } else if !current.is_empty() {
            if current.chars().count() >= 2 && STOPWORDS.binary_search(&current.as_str()).is_err() {
                tokens.push(stem_lightweight(&std::mem::take(&mut current)));
            } else {
                current.clear();
            }
        }
    }
    if !current.is_empty()
        && current.chars().count() >= 2
        && STOPWORDS.binary_search(&current.as_str()).is_err()
    {
        tokens.push(stem_lightweight(&current));
    }
    tokens
}

fn stem_lightweight(word: &str) -> String {
    if word.len() >= 5
        && word.is_ascii()
        && word.ends_with('s')
        && !word.ends_with("ss")
        && !word.ends_with("us")
        && !word.ends_with("is")
        && !word.ends_with("os")
    {
        if let Some(stem) = word.strip_suffix("ies")
            && stem.len() >= 3
        {
            return format!("{stem}y");
        }
        return word[..word.len() - 1].to_string();
    }
    word.to_string()
}

/// Computes token-set Jaccard similarity in `[0.0, 1.0]`.
pub fn jaccard_token_similarity(lhs: &str, rhs: &str) -> f64 {
    let left: BTreeSet<String> = tokenize_content_terms(lhs).into_iter().collect();
    let right: BTreeSet<String> = tokenize_content_terms(rhs).into_iter().collect();
    if left.is_empty() && right.is_empty() {
        return 1.0;
    }
    if left.is_empty() || right.is_empty() {
        return 0.0;
    }
    let inter = left.intersection(&right).count() as f64;
    let union = left.union(&right).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

/// Computes character k-shingle Jaccard similarity for near-duplicate / syndication detection.
pub fn char_shingle_similarity(lhs: &str, rhs: &str, k: usize) -> f64 {
    let k = k.max(2);
    let norm_l: Vec<char> = lhs
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    let norm_r: Vec<char> = rhs
        .chars()
        .filter(|c| c.is_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();

    if norm_l.len() < k || norm_r.len() < k {
        return if norm_l == norm_r { 1.0 } else { 0.0 };
    }

    let set_l: BTreeSet<&[char]> = norm_l.windows(k).collect();
    let set_r: BTreeSet<&[char]> = norm_r.windows(k).collect();
    let inter = set_l.intersection(&set_r).count() as f64;
    let union = set_l.union(&set_r).count() as f64;
    if union == 0.0 { 0.0 } else { inter / union }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_span_and_truncation_respect_multibyte_chars() {
        let sample = "Deep 研究 Engine 🚀 alpha";
        let truncated = safe_truncate_utf8(sample, 8);
        assert_eq!(truncated, "Deep 研究…");

        let span = TextSpan::new(0, "Deep 研究".len());
        assert_eq!(span.slice(sample), Some("Deep 研究"));

        let bad_span = TextSpan::new(0, 6); // mid-character in '研'
        assert_eq!(bad_span.slice(sample), None);
    }

    #[test]
    fn similarity_metrics_distinguish_duplicates_from_unrelated() {
        let a = "PostgreSQL MVCC vacuum reduces bloat on high-churn tables";
        let b = "PostgreSQL MVCC vacuum reduces bloat in high churn tables!";
        let c = "Solar battery storage tariffs declined across European utilities";
        assert!(jaccard_token_similarity(a, b) > 0.80);
        assert!(char_shingle_similarity(a, b, 4) > 0.75);
        assert!(jaccard_token_similarity(a, c) < 0.10);
    }
}
