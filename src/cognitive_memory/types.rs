//! Core domain identifiers, configuration schemas, UTF-8/CJK-aware token accounting,
//! content-addressed SHA-256 digests, and typed errors for the Cognitive Memory OS.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::OnceLock;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;
use uuid::Uuid;

/// Returns the current wall-clock timestamp in Unix epoch milliseconds.
pub fn current_epoch_ms() -> i64 {
    Timestamp::now().as_millisecond()
}

/// Formats an epoch-millisecond timestamp into RFC 3339 / ISO-8601 UTC string.
pub fn format_epoch_ms_iso(epoch_ms: i64) -> String {
    match Timestamp::from_millisecond(epoch_ms) {
        Ok(ts) => ts.to_string(),
        Err(_) => format!("epoch_ms:{epoch_ms}"),
    }
}

/// Parses an RFC 3339 timestamp string or integer millisecond literal into epoch milliseconds.
pub fn parse_timestamp_ms(raw: &str) -> Result<i64, CognitiveMemoryError> {
    let trimmed = raw.trim();
    if let Ok(ms) = trimmed.parse::<i64>() {
        return Ok(ms);
    }
    let ts: Timestamp = trimmed.parse().map_err(|err| {
        CognitiveMemoryError::InvalidTimestamp(format!("cannot parse '{trimmed}': {err}"))
    })?;
    Ok(ts.as_millisecond())
}

/// Strongly typed identifier for a Core Memory pinned block.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct MemoryBlockId(pub String);

impl MemoryBlockId {
    pub fn new(label: impl Into<String>) -> Result<Self, CognitiveMemoryError> {
        let raw = label.into();
        let normalized = raw.trim().to_ascii_lowercase();
        if normalized.is_empty() {
            return Err(CognitiveMemoryError::Validation(
                "memory block label must not be empty".to_owned(),
            ));
        }
        if normalized.len() > 64 {
            return Err(CognitiveMemoryError::Validation(format!(
                "memory block label '{}' exceeds 64 bytes",
                normalized
            )));
        }
        if !normalized
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' || ch == '.')
        {
            return Err(CognitiveMemoryError::Validation(format!(
                "memory block label '{}' contains unsupported characters",
                normalized
            )));
        }
        Ok(Self(normalized))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for MemoryBlockId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strongly typed identifier for an episodic Recall Memory entry.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct RecallEntryId(pub String);

impl RecallEntryId {
    pub fn generate() -> Self {
        Self(format!("rec_{}", Uuid::now_v7().simple()))
    }

    pub fn from_raw(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for RecallEntryId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strongly typed identifier for a conversation or task session.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SessionId(pub String);

impl SessionId {
    pub fn generate() -> Self {
        Self(format!("sess_{}", Uuid::now_v7().simple()))
    }

    pub fn new(id: impl Into<String>) -> Result<Self, CognitiveMemoryError> {
        let s = id.into();
        let trimmed = s.trim();
        if trimmed.is_empty() {
            return Err(CognitiveMemoryError::Validation(
                "session id must not be empty".to_owned(),
            ));
        }
        Ok(Self(trimmed.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SessionId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strongly typed identifier for a virtual context memory page.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PageId(pub String);

impl PageId {
    pub fn generate() -> Self {
        Self(format!("pg_{}", Uuid::now_v7().simple()))
    }

    pub fn from_deterministic_key(key: &str) -> Self {
        let digest = ContentDigest::compute_str(key);
        Self(format!("pg_{}", &digest.as_hex()[..20]))
    }

    pub fn from_raw(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PageId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Strongly typed identifier for a hierarchical summary node.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct SummaryNodeId(pub String);

impl SummaryNodeId {
    pub fn generate() -> Self {
        Self(format!("sum_{}", Uuid::now_v7().simple()))
    }

    pub fn from_raw(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for SummaryNodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Monotonically increasing revision number for optimistic concurrency and snapshotting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
pub struct Revision(pub u64);

impl Revision {
    pub const INITIAL: Self = Self(1);

    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    pub fn value(self) -> u64 {
        self.0
    }
}

impl fmt::Display for Revision {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "r{}", self.0)
    }
}

/// SHA-256 content-addressed digest encoded as a 64-character lowercase hex string.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ContentDigest(String);

impl ContentDigest {
    pub fn compute_bytes(bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(bytes);
        let raw = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in raw {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        Self(hex)
    }

    pub fn compute_str(text: &str) -> Self {
        Self::compute_bytes(text.as_bytes())
    }

    pub fn compute_parts(parts: &[&str]) -> Self {
        let mut hasher = Sha256::new();
        for (idx, part) in parts.iter().enumerate() {
            if idx > 0 {
                hasher.update([0x1f]);
            }
            hasher.update(part.as_bytes());
        }
        let raw = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in raw {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        Self(hex)
    }

    pub fn from_hex_unchecked(hex: impl Into<String>) -> Self {
        Self(hex.into())
    }

    pub fn as_hex(&self) -> &str {
        &self.0
    }

    pub fn short_hex(&self) -> &str {
        let end = self.0.len().min(12);
        &self.0[..end]
    }
}

impl fmt::Display for ContentDigest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Inclusive or half-open millisecond time interval `[start_ms, end_ms]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct TimeWindow {
    pub start_ms: Option<i64>,
    pub end_ms: Option<i64>,
}

impl TimeWindow {
    pub fn unbounded() -> Self {
        Self {
            start_ms: None,
            end_ms: None,
        }
    }

    pub fn between(start_ms: i64, end_ms: i64) -> Result<Self, CognitiveMemoryError> {
        if end_ms < start_ms {
            return Err(CognitiveMemoryError::InvalidTemporalWindow { start_ms, end_ms });
        }
        Ok(Self {
            start_ms: Some(start_ms),
            end_ms: Some(end_ms),
        })
    }

    pub fn since(start_ms: i64) -> Self {
        Self {
            start_ms: Some(start_ms),
            end_ms: None,
        }
    }

    pub fn until(end_ms: i64) -> Self {
        Self {
            start_ms: None,
            end_ms: Some(end_ms),
        }
    }

    pub fn contains(&self, timestamp_ms: i64) -> bool {
        if let Some(s) = self.start_ms
            && timestamp_ms < s
        {
            return false;
        }
        if let Some(e) = self.end_ms
            && timestamp_ms > e
        {
            return false;
        }
        true
    }
}

/// Comprehensive typed error hierarchy for the Cognitive Memory subsystem.
#[derive(Debug, Error)]
pub enum CognitiveMemoryError {
    #[error("validation error: {0}")]
    Validation(String),

    #[error("core memory block '{0}' not found")]
    BlockNotFound(String),

    #[error("core memory block '{0}' already exists")]
    BlockAlreadyExists(String),

    #[error("core memory block '{0}' is read-only and cannot be mutated")]
    BlockReadOnly(String),

    #[error(
        "core memory block '{label}' overflow: {actual_chars} chars ({actual_tokens} tokens) exceeds limit {max_chars} chars ({max_tokens} tokens)"
    )]
    BlockCapacityExceeded {
        label: String,
        actual_chars: usize,
        max_chars: usize,
        actual_tokens: usize,
        max_tokens: usize,
    },

    #[error("total core memory budget exceeded: {requested_tokens} tokens > {budget_tokens} budget")]
    TotalCoreBudgetExceeded {
        requested_tokens: usize,
        budget_tokens: usize,
    },

    #[error("core_memory_replace target substring not found in block '{label}': {hint}")]
    ReplaceTargetNotFound { label: String, hint: String },

    #[error(
        "core_memory_replace target is ambiguous in block '{label}': matched {occurrences} times; provide more surrounding context"
    )]
    ReplaceTargetAmbiguous { label: String, occurrences: usize },

    #[error(
        "optimistic concurrency conflict on '{resource}': expected revision {expected}, actual {actual}"
    )]
    RevisionConflict {
        resource: String,
        expected: u64,
        actual: u64,
    },

    #[error("revision {revision} not found in edit history for block '{label}'")]
    RevisionNotFound { label: String, revision: u64 },

    #[error("recall entry '{0}' not found")]
    RecallEntryNotFound(String),

    #[error("session '{0}' not found")]
    SessionNotFound(String),

    #[error("virtual page '{0}' not found")]
    PageNotFound(String),

    #[error("virtual page '{0}' is pinned and cannot be evicted")]
    PagePinned(String),

    #[error("summary node '{0}' not found")]
    SummaryNotFound(String),

    #[error("invalid temporal window: end_ms ({end_ms}) < start_ms ({start_ms})")]
    InvalidTemporalWindow { start_ms: i64, end_ms: i64 },

    #[error("invalid timestamp: {0}")]
    InvalidTimestamp(String),

    #[error("context window budget invariant violated: {0}")]
    BudgetInvariant(String),

    #[error("sqlite storage error: {0}")]
    Sqlite(#[from] rusqlite::Error),

    #[error("json serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// Token and character budget allocation across the Virtual Context Memory OS zones.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CognitiveMemoryConfig {
    /// Total model context window in tokens (e.g., 32_768 or 128_000).
    pub max_context_tokens: usize,
    /// Reserved tokens for system prompt instructions & tool schemas.
    pub system_instruction_reserve_tokens: usize,
    /// Maximum aggregate token budget across all pinned Core Memory blocks.
    pub core_memory_budget_tokens: usize,
    /// Maximum token budget for hierarchical episodic summary buffer.
    pub summary_buffer_budget_tokens: usize,
    /// Maximum token budget for paged-in virtual pages + active FIFO message queue.
    pub working_recall_budget_tokens: usize,
    /// Reserved generation output headroom tokens.
    pub generation_headroom_tokens: usize,
    /// Default character cap for a newly created Core Memory block.
    pub default_block_char_limit: usize,
    /// Default token cap for a newly created Core Memory block.
    pub default_block_token_limit: usize,
    /// Target token size of a single coalesced Virtual Page.
    pub target_page_tokens: usize,
    /// Utilization ratio (0.0..1.0) at which Elevated pressure is signaled.
    pub elevated_pressure_ratio: f64,
    /// Utilization ratio (0.0..1.0) at which Warning alert is injected into context.
    pub warning_pressure_ratio: f64,
    /// Utilization ratio (0.0..1.0) at which automatic page-out & summarization triggers fire.
    pub eviction_trigger_ratio: f64,
    /// Target utilization ratio after an automatic eviction & compaction pass completes.
    pub post_eviction_target_ratio: f64,
    /// Minimum number of recent turns in the active FIFO tail protected from eviction.
    pub protected_recent_turns: usize,
    /// Maximum tokens allowed in a single extractive summary node.
    pub summary_node_max_tokens: usize,
}

impl Default for CognitiveMemoryConfig {
    fn default() -> Self {
        Self {
            max_context_tokens: 16_384,
            system_instruction_reserve_tokens: 1_536,
            core_memory_budget_tokens: 3_072,
            summary_buffer_budget_tokens: 2_048,
            working_recall_budget_tokens: 7_680,
            generation_headroom_tokens: 2_048,
            default_block_char_limit: 2_500,
            default_block_token_limit: 900,
            target_page_tokens: 512,
            elevated_pressure_ratio: 0.65,
            warning_pressure_ratio: 0.78,
            eviction_trigger_ratio: 0.88,
            post_eviction_target_ratio: 0.62,
            protected_recent_turns: 4,
            summary_node_max_tokens: 280,
        }
    }
}

impl CognitiveMemoryConfig {
    /// Creates a compact configuration suitable for deterministic unit tests or tight budgets.
    pub fn compact_for_budget(max_context_tokens: usize) -> Result<Self, CognitiveMemoryError> {
        if max_context_tokens < 400 {
            return Err(CognitiveMemoryError::BudgetInvariant(format!(
                "max_context_tokens ({max_context_tokens}) must be at least 400"
            )));
        }
        let sys = max_context_tokens / 10;
        let core = (max_context_tokens * 20) / 100;
        let summary = (max_context_tokens * 12) / 100;
        let gen_headroom = (max_context_tokens * 13) / 100;
        let working = max_context_tokens.saturating_sub(sys + core + summary + gen_headroom);
        let cfg = Self {
            max_context_tokens,
            system_instruction_reserve_tokens: sys,
            core_memory_budget_tokens: core,
            summary_buffer_budget_tokens: summary,
            working_recall_budget_tokens: working,
            generation_headroom_tokens: gen_headroom,
            default_block_char_limit: (core * 2).max(256),
            default_block_token_limit: (core / 2).max(96),
            target_page_tokens: (working / 5).max(48),
            elevated_pressure_ratio: 0.62,
            warning_pressure_ratio: 0.75,
            eviction_trigger_ratio: 0.86,
            post_eviction_target_ratio: 0.58,
            protected_recent_turns: 2,
            summary_node_max_tokens: (summary / 3).max(48),
        };
        cfg.validate()?;
        Ok(cfg)
    }

    /// Validates that zone budgets and watermark ratios satisfy monotonic invariants.
    pub fn validate(&self) -> Result<(), CognitiveMemoryError> {
        let sum = self
            .system_instruction_reserve_tokens
            .saturating_add(self.core_memory_budget_tokens)
            .saturating_add(self.summary_buffer_budget_tokens)
            .saturating_add(self.working_recall_budget_tokens)
            .saturating_add(self.generation_headroom_tokens);
        if sum > self.max_context_tokens {
            return Err(CognitiveMemoryError::BudgetInvariant(format!(
                "zone budgets sum ({sum}) exceeds max_context_tokens ({})",
                self.max_context_tokens
            )));
        }
        if !(0.1..1.0).contains(&self.elevated_pressure_ratio)
            || !(self.elevated_pressure_ratio < self.warning_pressure_ratio)
            || !(self.warning_pressure_ratio < self.eviction_trigger_ratio)
            || !(self.eviction_trigger_ratio <= 1.0)
        {
            return Err(CognitiveMemoryError::BudgetInvariant(
                "pressure ratios must satisfy 0.1 <= elevated < warning < eviction <= 1.0"
                    .to_owned(),
            ));
        }
        if self.post_eviction_target_ratio >= self.eviction_trigger_ratio
            || self.post_eviction_target_ratio <= 0.05
        {
            return Err(CognitiveMemoryError::BudgetInvariant(
                "post_eviction_target_ratio must be in (0.05, eviction_trigger_ratio)".to_owned(),
            ));
        }
        if self.target_page_tokens == 0 {
            return Err(CognitiveMemoryError::BudgetInvariant(
                "target_page_tokens must be > 0".to_owned(),
            ));
        }
        Ok(())
    }
}

/// Multilingual UTF-8 & CJK-aware heuristic BPE token estimator and safe string slicer.
///
/// Accounts separately for:
/// - CJK Unified Ideographs, Hiragana, Katakana, Hangul (~1.15 tokens per character in modern BPE)
/// - Emoji / astral plane codepoints (~2.0 tokens per scalar value)
/// - ASCII alphanumeric runs (~1 token per 4.0 characters, or 1 token per short identifier)
/// - Code/punctuation symbols (~0.65 tokens per symbol cluster)
#[derive(Debug, Clone, Copy, Default)]
pub struct TokenEstimator;

impl TokenEstimator {
    /// Estimates the BPE token count of `text` with script-sensitive weighting.
    pub fn estimate_tokens(text: &str) -> usize {
        if text.is_empty() {
            return 0;
        }
        let mut units_x100: usize = 0;
        let mut ascii_word_len: usize = 0;

        let flush_ascii_word = |len: usize, acc: &mut usize| {
            if len == 0 {
                return;
            }
            if len <= 3 {
                *acc += 100;
            } else {
                // ~1 token per 3.8 chars for English/code identifiers
                *acc += (len * 100).div_ceil(380) * 100;
            }
        };

        for ch in text.chars() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                ascii_word_len += 1;
                continue;
            }
            flush_ascii_word(ascii_word_len, &mut units_x100);
            ascii_word_len = 0;

            if ch.is_ascii_whitespace() {
                units_x100 += 18;
            } else if ch.is_ascii_punctuation() {
                units_x100 += 60;
            } else if is_cjk_or_kana_or_hangul(ch) {
                units_x100 += 115;
            } else if (ch as u32) >= 0x1_0000 {
                units_x100 += 200;
            } else {
                units_x100 += 95;
            }
        }
        flush_ascii_word(ascii_word_len, &mut units_x100);

        units_x100.div_ceil(100).max(1)
    }

    /// Counts Unicode scalar values (`char`s) rather than raw UTF-8 bytes.
    pub fn count_chars(text: &str) -> usize {
        text.chars().count()
    }

    /// Safely truncates `text` to at most `max_chars` Unicode scalar values on valid UTF-8
    /// boundaries, appending `ellipsis` if truncated while respecting `max_chars`.
    pub fn truncate_chars_safe(text: &str, max_chars: usize, ellipsis: &str) -> String {
        let total_chars = text.chars().count();
        if total_chars <= max_chars {
            return text.to_owned();
        }
        if max_chars == 0 {
            return String::new();
        }
        let ell_chars = ellipsis.chars().count();
        if max_chars <= ell_chars {
            return text.chars().take(max_chars).collect();
        }
        let keep = max_chars - ell_chars;
        let end_byte = text
            .char_indices()
            .nth(keep)
            .map(|(idx, _)| idx)
            .unwrap_or(text.len());
        let mut out = String::with_capacity(end_byte + ellipsis.len());
        out.push_str(&text[..end_byte]);
        out.push_str(ellipsis);
        out
    }

    /// Safely truncates `text` so its estimated token count does not exceed `max_tokens`.
    pub fn truncate_to_token_budget(text: &str, max_tokens: usize) -> String {
        if max_tokens == 0 {
            return String::new();
        }
        if Self::estimate_tokens(text) <= max_tokens {
            return text.to_owned();
        }
        let char_positions: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
        let mut lo = 0usize;
        let mut hi = char_positions.len();
        while lo < hi {
            let mid = lo + (hi - lo).div_ceil(2);
            let slice_end = if mid >= char_positions.len() {
                text.len()
            } else {
                char_positions[mid]
            };
            let candidate = &text[..slice_end];
            if Self::estimate_tokens(candidate) <= max_tokens {
                lo = mid;
            } else {
                hi = mid - 1;
            }
        }
        let final_end = if lo >= char_positions.len() {
            text.len()
        } else {
            char_positions[lo]
        };
        text[..final_end].trim_end().to_owned()
    }
}

/// Returns true if `ch` belongs to CJK Unified Ideographs, Hiragana, Katakana, or Hangul blocks.
pub fn is_cjk_or_kana_or_hangul(ch: char) -> bool {
    let u = ch as u32;
    matches!(
        u,
        0x3040..=0x30FF // Hiragana & Katakana
        | 0x3400..=0x4DBF // CJK Extension A
        | 0x4E00..=0x9FFF // CJK Unified Ideographs
        | 0xAC00..=0xD7AF // Hangul Syllables
        | 0xF900..=0xFAFF // CJK Compatibility Ideographs
        | 0x20000..=0x2CEAF // CJK Extensions B..F
    )
}

/// Shared Jieba CJK + Latin lexical tokenizer used across Recall Memory, Summarizer, and Hybrid Index.
pub fn tokenize_multilingual(text: &str) -> Vec<String> {
    static JIEBA: OnceLock<jieba_rs::Jieba> = OnceLock::new();
    let jieba = JIEBA.get_or_init(jieba_rs::Jieba::new);
    jieba
        .cut_for_search(text, true)
        .into_iter()
        .flat_map(|tok| tok.word.split(|ch: char| !ch.is_alphanumeric() && ch != '_'))
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect()
}

/// Arbitrary key-value string metadata map attached to blocks, entries, or pages.
pub type MetadataMap = BTreeMap<String, String>;
