//! Content-Addressed Large Tool-Output Offloader with Head/Tail/Grep & Structural Previews.
//!
//! Prevents multi-hundred-kilobyte tool outputs (build logs, test dumps, minified JSON, git diffs,
//! file reads) from flooding the active KV-cache window by offloading raw payloads into a
//! SHA-256 content-addressed store and substituting compact, UTF-8 safe previews enriched with
//! structural outlines and automatic diagnostic error grep highlights.

use std::collections::{BTreeMap, VecDeque};
use std::fs;
use std::path::{Path, PathBuf};

use regex::Regex;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::artifact_outline::{
    ArtifactContentKind, build_structural_outline, detect_content_kind, truncate_utf8_chars,
};
use super::tokenizer::CalibratedTokenizer;
use super::types::{ArtifactHandleRef, ContentPart, ContextMessage, ProviderFamily};
use super::{ContextEngineError, Result};

/// Thresholds and preview formatting rules for tool-output offloading.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactOffloadConfig {
    /// Minimum UTF-8 byte length that triggers offloading regardless of token estimate.
    pub offload_threshold_bytes: usize,
    /// Minimum estimated token count that triggers offloading.
    pub offload_threshold_tokens: usize,
    /// Number of leading lines retained verbatim in the preview.
    pub preview_head_lines: usize,
    /// Number of trailing lines retained verbatim in the preview.
    pub preview_tail_lines: usize,
    /// Maximum Unicode scalar characters rendered per single preview line (guards minified 1-line JSON).
    pub max_chars_per_preview_line: usize,
    /// Maximum diagnostic grep highlight lines surfaced from the elided middle region.
    pub max_diagnostic_highlights: usize,
    /// Maximum lines returned in a single [`ArtifactOffloader::inspect_line_range`] query.
    pub max_inspect_slice_lines: usize,
    /// Maximum cumulative in-memory bytes retained before evicting oldest unpinned entries.
    pub max_in_memory_store_bytes: usize,
    /// Optional filesystem directory where offloaded payloads are durably spilled.
    pub spill_directory: Option<PathBuf>,
}

impl Default for ArtifactOffloadConfig {
    fn default() -> Self {
        Self {
            offload_threshold_bytes: 12_288,
            offload_threshold_tokens: 2_800,
            preview_head_lines: 20,
            preview_tail_lines: 15,
            max_chars_per_preview_line: 240,
            max_diagnostic_highlights: 12,
            max_inspect_slice_lines: 250,
            max_in_memory_store_bytes: 64 * 1024 * 1024,
            spill_directory: None,
        }
    }
}

/// Full record of an offloaded payload stored in [`ArtifactOffloader`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredArtifact {
    pub artifact_id: String,
    pub sha256_hex: String,
    pub content_kind: ArtifactContentKind,
    pub original_bytes: usize,
    pub original_tokens: usize,
    pub line_count: usize,
    pub structural_outline: String,
    pub diagnostic_highlights: Vec<String>,
    pub raw_content: Option<String>,
    pub spilled_path: Option<PathBuf>,
}

/// Paginated line-range slice retrieved on demand from an offloaded artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactInspectSlice {
    pub artifact_id: String,
    pub start_line: usize,
    pub end_line: usize,
    pub total_lines: usize,
    pub has_more_after: bool,
    pub formatted_lines: String,
}

/// Regex search match with surrounding line context inside an offloaded artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactQueryMatch {
    pub line_number: usize,
    pub matched_line: String,
    pub before_context: Vec<(usize, String)>,
    pub after_context: Vec<(usize, String)>,
}

/// Content-addressed SHA-256 artifact store and preview synthesizer for large tool outputs.
#[derive(Debug, Clone)]
pub struct ArtifactOffloader {
    config: ArtifactOffloadConfig,
    diagnostic_re: Regex,
    symbol_re: Regex,
    entries: BTreeMap<String, StoredArtifact>,
    lru_order: VecDeque<String>,
    resident_bytes: usize,
    total_offloaded_count: u64,
    total_tokens_saved: u64,
}

impl Default for ArtifactOffloader {
    fn default() -> Self {
        Self::new(ArtifactOffloadConfig::default()).expect("built-in offloader regexes are valid")
    }
}

impl ArtifactOffloader {
    /// Creates a new [`ArtifactOffloader`] with pre-compiled diagnostic and symbol extractors.
    pub fn new(config: ArtifactOffloadConfig) -> Result<Self> {
        let diagnostic_re = Regex::new(
            r"(?i)(?:\berror(?:\[E\d+\]|:)|\bfailed\b|\bfailure\b|\bpanicked at\b|\btraceback\b|\bexception\b|\bfatal\b|\bwarning:|\bstatus[= ]\s*(?:4\d\d|5\d\d)\b)",
        )
        .map_err(|e| ContextEngineError::InvalidPattern {
            pattern: "diagnostic_re".to_owned(),
            reason: e.to_string(),
        })?;

        let symbol_re = Regex::new(
            r"^\s*(?:pub(?:\([^)]+\))?\s+)?(?:async\s+)?(?:fn|struct|enum|trait|mod|type|impl|class|interface|def|function)\s+[A-Za-z_][A-Za-z0-9_]*",
        )
        .map_err(|e| ContextEngineError::InvalidPattern {
            pattern: "symbol_re".to_owned(),
            reason: e.to_string(),
        })?;

        Ok(Self {
            config,
            diagnostic_re,
            symbol_re,
            entries: BTreeMap::new(),
            lru_order: VecDeque::new(),
            resident_bytes: 0,
            total_offloaded_count: 0,
            total_tokens_saved: 0,
        })
    }

    /// Number of unique artifacts currently indexed.
    pub fn stored_count(&self) -> usize {
        self.entries.len()
    }

    /// Cumulative tokens saved across all offloaded tool results in this offloader's lifetime.
    pub const fn total_tokens_saved(&self) -> u64 {
        self.total_tokens_saved
    }

    /// Cumulative count of offloaded payloads processed.
    pub const fn total_offloaded_count(&self) -> u64 {
        self.total_offloaded_count
    }

    /// Checks whether `content` exceeds configured byte or token thresholds.
    pub fn should_offload(&self, utf8_bytes: usize, estimated_tokens: usize) -> bool {
        utf8_bytes >= self.config.offload_threshold_bytes
            || estimated_tokens >= self.config.offload_threshold_tokens
    }

    /// Scans all [`ContentPart::ToolResult`] blocks in `message`, offloading oversized outputs in place.
    pub fn offload_message_tool_results(
        &mut self,
        tokenizer: &CalibratedTokenizer,
        provider: ProviderFamily,
        model_id: &str,
        message: &mut ContextMessage,
    ) -> Result<usize> {
        let mut offloaded_in_msg = 0_usize;
        let family = super::tokenizer::TokenizerFamily::infer(provider, model_id);

        for part in &mut message.parts {
            if let ContentPart::ToolResult {
                tool_name,
                content,
                offloaded,
                ..
            } = part
            {
                if offloaded.is_some() {
                    continue;
                }
                let est = tokenizer.estimate_text_for_model(family, model_id, content);
                if !self.should_offload(content.len(), est.calibrated_tokens) {
                    continue;
                }
                let handle = self.store_and_summarize(
                    content,
                    est.calibrated_tokens,
                    tool_name.as_deref(),
                    tokenizer,
                    family,
                    model_id,
                )?;
                *offloaded = Some(handle);
                offloaded_in_msg += 1;
            }
        }
        Ok(offloaded_in_msg)
    }

    /// Stores `raw_content` by SHA-256 content address and returns an [`ArtifactHandleRef`] preview.
    pub fn store_and_summarize(
        &mut self,
        raw_content: &str,
        original_tokens: usize,
        tool_hint: Option<&str>,
        tokenizer: &CalibratedTokenizer,
        family: super::tokenizer::TokenizerFamily,
        model_id: &str,
    ) -> Result<ArtifactHandleRef> {
        let sha256_hex = compute_sha256_hex(raw_content.as_bytes());
        let artifact_id = format!("art_{}", &sha256_hex[..24]);

        let lines: Vec<&str> = raw_content.split('\n').collect();
        let line_count = lines.len();
        let content_kind = detect_content_kind(raw_content, &lines, tool_hint, &self.diagnostic_re);
        let structural_outline = self.build_structural_outline(content_kind, raw_content, &lines);
        let head_end = self.config.preview_head_lines.min(line_count);
        let tail_start = line_count.saturating_sub(self.config.preview_tail_lines).max(head_end);

        let diagnostic_highlights =
            self.extract_middle_diagnostics(&lines, head_end, tail_start);
        let preview_text = self.compose_preview(
            &artifact_id,
            content_kind,
            raw_content.len(),
            original_tokens,
            line_count,
            &structural_outline,
            &lines,
            head_end,
            tail_start,
            &diagnostic_highlights,
        );

        let preview_tokens = tokenizer
            .estimate_text_for_model(family, model_id, &preview_text)
            .calibrated_tokens;
        self.total_offloaded_count += 1;
        self.total_tokens_saved += original_tokens.saturating_sub(preview_tokens) as u64;

        if !self.entries.contains_key(&artifact_id) {
            let spilled_path = if let Some(dir) = &self.config.spill_directory {
                Some(spill_artifact_to_disk(dir, &artifact_id, raw_content)?)
            } else {
                None
            };

            let raw_bytes = raw_content.len();
            self.evict_until_capacity_allows(raw_bytes);

            let record = StoredArtifact {
                artifact_id: artifact_id.clone(),
                sha256_hex: sha256_hex.clone(),
                content_kind,
                original_bytes: raw_bytes,
                original_tokens,
                line_count,
                structural_outline,
                diagnostic_highlights: diagnostic_highlights.clone(),
                raw_content: Some(raw_content.to_owned()),
                spilled_path,
            };
            self.resident_bytes += raw_bytes;
            self.lru_order.push_back(artifact_id.clone());
            self.entries.insert(artifact_id.clone(), record);
        }

        Ok(ArtifactHandleRef {
            artifact_id,
            sha256_hex,
            original_bytes: raw_content.len(),
            original_tokens,
            content_kind: content_kind.as_str().to_owned(),
            line_count,
            preview_text,
            diagnostic_highlights,
        })
    }

    /// Retrieves metadata for a stored artifact by `artifact_id`.
    pub fn get_metadata(&self, artifact_id: &str) -> Option<&StoredArtifact> {
        self.entries.get(artifact_id)
    }

    /// Reads the full UTF-8 content of an offloaded artifact from memory or spilled disk file.
    pub fn load_full_content(&self, artifact_id: &str) -> Result<String> {
        let entry = self.entries.get(artifact_id).ok_or_else(|| {
            ContextEngineError::ArtifactNotFound {
                artifact_id: artifact_id.to_owned(),
            }
        })?;
        if let Some(in_mem) = &entry.raw_content {
            return Ok(in_mem.clone());
        }
        if let Some(path) = &entry.spilled_path {
            return fs::read_to_string(path).map_err(|source| ContextEngineError::ArtifactIo {
                path: path.display().to_string(),
                source,
            });
        }
        Err(ContextEngineError::ArtifactNotFound {
            artifact_id: artifact_id.to_owned(),
        })
    }

    /// Paginates 1-indexed inclusive line range `[start_line..=end_line]` from an offloaded artifact.
    pub fn inspect_line_range(
        &self,
        artifact_id: &str,
        start_line: usize,
        end_line: usize,
    ) -> Result<ArtifactInspectSlice> {
        if start_line == 0 || end_line < start_line {
            return Err(ContextEngineError::InvalidArtifactRange {
                start: start_line,
                end: end_line,
                reason: "line numbers are 1-indexed and require start_line <= end_line".to_owned(),
            });
        }

        let full = self.load_full_content(artifact_id)?;
        let lines: Vec<&str> = full.split('\n').collect();
        let total_lines = lines.len();

        if start_line > total_lines {
            return Err(ContextEngineError::InvalidArtifactRange {
                start: start_line,
                end: end_line,
                reason: format!("start_line exceeds total_lines ({total_lines})"),
            });
        }

        let capped_end = end_line
            .min(total_lines)
            .min(start_line + self.config.max_inspect_slice_lines.saturating_sub(1));

        let mut formatted = String::new();
        for line_no in start_line..=capped_end {
            if !formatted.is_empty() {
                formatted.push('\n');
            }
            let clamped = truncate_utf8_chars(lines[line_no - 1], 1024);
            formatted.push_str(&format!("L{line_no:>5}: {clamped}"));
        }

        Ok(ArtifactInspectSlice {
            artifact_id: artifact_id.to_owned(),
            start_line,
            end_line: capped_end,
            total_lines,
            has_more_after: capped_end < total_lines,
            formatted_lines: formatted,
        })
    }

    /// Searches an offloaded artifact by regex `pattern`, returning matches with surrounding context lines.
    pub fn grep_artifact(
        &self,
        artifact_id: &str,
        pattern: &str,
        context_lines: usize,
        max_matches: usize,
    ) -> Result<Vec<ArtifactQueryMatch>> {
        let query_re = Regex::new(pattern).map_err(|e| ContextEngineError::InvalidPattern {
            pattern: pattern.to_owned(),
            reason: e.to_string(),
        })?;

        let full = self.load_full_content(artifact_id)?;
        let lines: Vec<&str> = full.split('\n').collect();
        let cap = max_matches.max(1);
        let mut results = Vec::new();

        for (idx, &line) in lines.iter().enumerate() {
            if !query_re.is_match(line) {
                continue;
            }
            let before_start = idx.saturating_sub(context_lines);
            let after_end = (idx + 1 + context_lines).min(lines.len());

            let before_context = (before_start..idx)
                .map(|b| (b + 1, truncate_utf8_chars(lines[b], 300)))
                .collect();
            let after_context = ((idx + 1)..after_end)
                .map(|a| (a + 1, truncate_utf8_chars(lines[a], 300)))
                .collect();

            results.push(ArtifactQueryMatch {
                line_number: idx + 1,
                matched_line: truncate_utf8_chars(line, 400),
                before_context,
                after_context,
            });
            if results.len() >= cap {
                break;
            }
        }
        Ok(results)
    }

    fn build_structural_outline(
        &self,
        kind: ArtifactContentKind,
        raw: &str,
        lines: &[&str],
    ) -> String {
        build_structural_outline(kind, raw, lines, &self.diagnostic_re, &self.symbol_re)
    }

    fn extract_middle_diagnostics(
        &self,
        lines: &[&str],
        head_end: usize,
        tail_start: usize,
    ) -> Vec<String> {
        if head_end >= tail_start || self.config.max_diagnostic_highlights == 0 {
            return Vec::new();
        }
        let mut out = Vec::new();
        for (offset, &line) in lines[head_end..tail_start].iter().enumerate() {
            if self.diagnostic_re.is_match(line) {
                let line_no = head_end + offset + 1;
                out.push(format!(
                    "L{line_no}: {}",
                    truncate_utf8_chars(line.trim(), self.config.max_chars_per_preview_line)
                ));
                if out.len() >= self.config.max_diagnostic_highlights {
                    break;
                }
            }
        }
        out
    }

    #[allow(clippy::too_many_arguments)]
    fn compose_preview(
        &self,
        artifact_id: &str,
        kind: ArtifactContentKind,
        original_bytes: usize,
        original_tokens: usize,
        line_count: usize,
        outline: &str,
        lines: &[&str],
        head_end: usize,
        tail_start: usize,
        highlights: &[String],
    ) -> String {
        let mut buf = String::with_capacity(2048);
        buf.push_str(&format!(
            "[OffloadedArtifact id={artifact_id} kind={} bytes={original_bytes} est_tokens={original_tokens} lines={line_count}]\n",
            kind.as_str()
        ));
        buf.push_str(&format!("Outline: {outline}\n"));

        buf.push_str("--- HEAD ---\n");
        for (idx, &line) in lines[..head_end].iter().enumerate() {
            let clamped = truncate_utf8_chars(line, self.config.max_chars_per_preview_line);
            buf.push_str(&format!("L{:>4}: {clamped}\n", idx + 1));
        }

        let elided = tail_start.saturating_sub(head_end);
        if elided > 0 {
            buf.push_str(&format!(
                "... [{elided} middle lines elided; recall via inspect_line_range(\"{artifact_id}\", {}, {}) or grep_artifact(\"{artifact_id}\", pattern)] ...\n",
                head_end + 1,
                tail_start
            ));
        }

        if !highlights.is_empty() {
            buf.push_str("--- DIAGNOSTIC GREP HIGHLIGHTS ---\n");
            for h in highlights {
                buf.push_str(h);
                buf.push('\n');
            }
        }

        if tail_start < line_count {
            buf.push_str("--- TAIL ---\n");
            for (offset, &line) in lines[tail_start..].iter().enumerate() {
                let clamped = truncate_utf8_chars(line, self.config.max_chars_per_preview_line);
                buf.push_str(&format!("L{:>4}: {clamped}\n", tail_start + offset + 1));
            }
        }
        buf
    }

    fn evict_until_capacity_allows(&mut self, incoming_bytes: usize) {
        let cap = self.config.max_in_memory_store_bytes;
        if cap == 0 {
            return;
        }
        while self.resident_bytes + incoming_bytes > cap {
            let Some(oldest_id) = self.lru_order.pop_front() else {
                break;
            };
            if let Some(entry) = self.entries.get_mut(&oldest_id) {
                if entry.spilled_path.is_some() {
                    if let Some(raw) = entry.raw_content.take() {
                        self.resident_bytes = self.resident_bytes.saturating_sub(raw.len());
                    }
                } else if let Some(removed) = self.entries.remove(&oldest_id) {
                    if let Some(raw) = removed.raw_content {
                        self.resident_bytes = self.resident_bytes.saturating_sub(raw.len());
                    }
                }
            }
        }
    }
}

fn compute_sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut out = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn spill_artifact_to_disk(dir: &Path, artifact_id: &str, content: &str) -> Result<PathBuf> {
    fs::create_dir_all(dir).map_err(|source| ContextEngineError::ArtifactIo {
        path: dir.display().to_string(),
        source,
    })?;
    let final_path = dir.join(format!("{artifact_id}.txt"));
    if final_path.exists() {
        return Ok(final_path);
    }
    let tmp_path = dir.join(format!(".{artifact_id}.tmp.{}", std::process::id()));
    fs::write(&tmp_path, content.as_bytes()).map_err(|source| ContextEngineError::ArtifactIo {
        path: tmp_path.display().to_string(),
        source,
    })?;
    fs::rename(&tmp_path, &final_path).map_err(|source| ContextEngineError::ArtifactIo {
        path: final_path.display().to_string(),
        source,
    })?;
    Ok(final_path)
}
