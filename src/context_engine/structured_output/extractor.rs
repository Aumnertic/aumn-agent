//! Conversational Prose, `<think>` Trace & Markdown-Fence JSON Candidate Extractor.
//!
//! Isolates target JSON payloads from noisy LLM outputs containing chain-of-thought
//! `<think>...</think>` / `<reasoning>...</reasoning>` traces, conversational preamble/epilogue,
//! and ```` ```json ... ``` ```` or unclosed truncated Markdown code fences.

use serde::{Deserialize, Serialize};

/// Origin format from which a JSON candidate block was extracted.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExtractionSource {
    ExplicitJsonFence,
    UnlabelledCodeFence,
    BalancedProseSpan,
    RawTrimmedBody,
}

/// Extracted JSON candidate string ranked for repair and schema validation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractedJsonCandidate {
    pub source: ExtractionSource,
    pub payload: String,
    pub stripped_thinking_chars: usize,
    pub is_balanced_delimiters: bool,
}

/// Stateless extractor stripping reasoning traces and locating JSON candidates in LLM text.
#[derive(Debug, Clone, Default)]
pub struct MarkdownJsonExtractor;

impl MarkdownJsonExtractor {
    /// Strips `<think>...</think>`, `<thinking>...</thinking>`, and `<reasoning>...</reasoning>`
    /// segments from `raw`, returning `(cleaned_text, stripped_char_count)`.
    pub fn strip_thinking_traces(raw: &str) -> (String, usize) {
        let mut current = raw.to_owned();
        let mut stripped_chars = 0_usize;

        for (open_tag, close_tag) in [
            ("<think>", "</think>"),
            ("<thinking>", "</thinking>"),
            ("<reasoning>", "</reasoning>"),
        ] {
            loop {
                let lower = current.to_ascii_lowercase();
                let Some(start) = lower.find(open_tag) else {
                    break;
                };
                if let Some(rel_end) = lower[start + open_tag.len()..].find(close_tag) {
                    let end = start + open_tag.len() + rel_end + close_tag.len();
                    stripped_chars += current[start..end].chars().count();
                    current.replace_range(start..end, "");
                } else {
                    // Unclosed trailing thinking tag: only strip if there is non-empty text before it!
                    if !current[..start].trim().is_empty() {
                        stripped_chars += current[start..].chars().count();
                        current.truncate(start);
                    }
                    break;
                }
            }
        }
        (current, stripped_chars)
    }

    /// Extracts and ranks all plausible JSON object/array blocks from `raw_llm_output`.
    pub fn extract_candidates(&self, raw_llm_output: &str) -> Vec<ExtractedJsonCandidate> {
        let (cleaned, stripped_thinking_chars) = Self::strip_thinking_traces(raw_llm_output);
        let trimmed = cleaned.trim();
        if trimmed.is_empty() {
            return Vec::new();
        }

        let mut candidates = Vec::new();

        // 1. Scan Markdown fenced blocks (```json ... ``` or ``` ... ```, including unclosed tail fences!)
        extract_fenced_candidates(trimmed, stripped_thinking_chars, &mut candidates);

        // 2. Scan balanced `{...}` and `[...]` spans in prose (handles preamble + JSON + epilogue).
        extract_balanced_prose_spans(trimmed, stripped_thinking_chars, &mut candidates);

        // 3. Fallback: raw trimmed body if nothing matched yet.
        if candidates.is_empty() {
            candidates.push(ExtractedJsonCandidate {
                source: ExtractionSource::RawTrimmedBody,
                payload: trimmed.to_owned(),
                stripped_thinking_chars,
                is_balanced_delimiters: check_delimiters_balanced(trimmed),
            });
        }

        // Deduplicate identical payloads while keeping highest-priority source first.
        candidates.sort_by_key(|c| c.source);
        let mut unique: Vec<ExtractedJsonCandidate> = Vec::with_capacity(candidates.len());
        for cand in candidates {
            if !unique.iter().any(|u| u.payload == cand.payload) {
                unique.push(cand);
            }
        }
        unique
    }
}

fn extract_fenced_candidates(
    text: &str,
    stripped_thinking_chars: usize,
    out: &mut Vec<ExtractedJsonCandidate>,
) {
    let mut cursor = 0_usize;
    while let Some(rel_open) = text[cursor..].find("```") {
        let open_pos = cursor + rel_open;
        let after_ticks = open_pos + 3;
        let line_end = text[after_ticks..]
            .find('\n')
            .map_or(text.len(), |nl| after_ticks + nl);
        let lang_tag = text[after_ticks..line_end].trim().to_ascii_lowercase();
        let body_start = (line_end + 1).min(text.len());

        let (body_end, next_cursor) = if let Some(rel_close) = text[body_start..].find("```") {
            let close_pos = body_start + rel_close;
            (close_pos, close_pos + 3)
        } else {
            // Unclosed truncated fence -> take everything until EOF!
            (text.len(), text.len())
        };

        let body = text[body_start..body_end].trim();
        let is_json_lang = matches!(lang_tag.as_str(), "json" | "jsonc" | "json5");
        let looks_json = body.starts_with('{') || body.starts_with('[');

        if !body.is_empty() && (is_json_lang || (lang_tag.is_empty() && looks_json)) {
            out.push(ExtractedJsonCandidate {
                source: if is_json_lang {
                    ExtractionSource::ExplicitJsonFence
                } else {
                    ExtractionSource::UnlabelledCodeFence
                },
                payload: body.to_owned(),
                stripped_thinking_chars,
                is_balanced_delimiters: check_delimiters_balanced(body),
            });
        }

        cursor = next_cursor;
        if cursor >= text.len() {
            break;
        }
    }
}

fn extract_balanced_prose_spans(
    text: &str,
    stripped_thinking_chars: usize,
    out: &mut Vec<ExtractedJsonCandidate>,
) {
    let bytes = text.as_bytes();
    let mut i = 0_usize;

    while i < bytes.len() {
        if !matches!(bytes[i], b'{' | b'[') {
            i += 1;
            continue;
        }

        let start = i;
        let mut stack = vec![bytes[i]];
        let mut in_str = false;
        let mut esc = false;
        i += 1;

        while i < bytes.len() && !stack.is_empty() {
            let b = bytes[i];
            if in_str {
                if esc {
                    esc = false;
                } else if b == b'\\' {
                    esc = true;
                } else if b == b'"' {
                    in_str = false;
                }
            } else {
                match b {
                    b'"' => in_str = true,
                    b'{' | b'[' => stack.push(b),
                    b'}' => {
                        if stack.last() == Some(&b'{') {
                            stack.pop();
                        }
                    }
                    b']' => {
                        if stack.last() == Some(&b'[') {
                            stack.pop();
                        }
                    }
                    _ => {}
                }
            }
            i += 1;
        }

        let slice = text[start..i].trim();
        if !slice.is_empty() {
            out.push(ExtractedJsonCandidate {
                source: ExtractionSource::BalancedProseSpan,
                payload: slice.to_owned(),
                stripped_thinking_chars,
                is_balanced_delimiters: stack.is_empty() && !in_str,
            });
        }
    }
}

fn check_delimiters_balanced(s: &str) -> bool {
    let mut stack = Vec::new();
    let mut in_str = false;
    let mut esc = false;
    for ch in s.chars() {
        if in_str {
            if esc {
                esc = false;
            } else if ch == '\\' {
                esc = true;
            } else if ch == '"' {
                in_str = false;
            }
            continue;
        }
        match ch {
            '"' => in_str = true,
            '{' => stack.push('}'),
            '[' => stack.push(']'),
            '}' | ']' => {
                if stack.pop() != Some(ch) {
                    return false;
                }
            }
            _ => {}
        }
    }
    stack.is_empty() && !in_str
}
