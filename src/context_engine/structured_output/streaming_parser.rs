//! Streaming Partial-JSON Incremental Parser.
//!
//! Incrementally consumes arbitrary LLM token chunks (`feed_chunk(&mut self, delta: &str)`)
//! and synthesizes valid `serde_json::Value` partial snapshots at every token step —
//! autocompleting open string literals, dangling escape sequences (`\`, `\u00`), partial
//! keywords (`tru` -> `true`, `fal` -> `false`, `nu` -> `null`), trailing decimals/signs
//! (`42.` -> `42.0`, `-` -> `0`), incomplete object keys/colons, and arbitrarily nested
//! `[` / `{` stack frames while tracking committed vs optimistic JSON Pointer paths!

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::schema_ast::escape_json_pointer_token;

/// Controls how incomplete object keys (`{"user_na` or `{"title":`) are materialized in snapshots.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PartialFieldPolicy {
    /// Omit object fields whose value has not started yet (`{"a": 1, "b":` -> `{"a": 1}`).
    OmitPendingKey,
    /// Materialize pending keys with a `null` placeholder (`{"a": 1, "b":` -> `{"a": 1, "b": null}`).
    NullPlaceholderForPendingKey,
}

/// Snapshot emitted after feeding one or more streaming token chunks into [`StreamingJsonParser`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PartialJsonSnapshot {
    /// Synthesized valid JSON value (`None` only before the first `{`, `[`, `"`, digit, or literal arrives).
    pub value: Option<Value>,
    /// True once the root JSON value has balanced and closed cleanly.
    pub is_complete: bool,
    /// Total UTF-8 bytes buffered so far.
    pub buffered_bytes: usize,
    /// RFC 6901 JSON Pointer to the element or property currently actively streaming.
    pub active_pointer: String,
    /// Newly finalized RFC 6901 JSON Pointer subtrees closed during the latest `feed_chunk` call.
    pub newly_committed_pointers: Vec<String>,
}

#[derive(Debug, Clone)]
enum FrameKind {
    Object {
        current_key: Option<String>,
        reading_key: bool,
        saw_colon: bool,
    },
    Array {
        next_index: usize,
    },
}

/// Incremental streaming partial-JSON state machine and autocompleter.
#[derive(Debug, Clone)]
pub struct StreamingJsonParser {
    policy: PartialFieldPolicy,
    buffer: String,
    committed_pointers: Vec<String>,
}

impl Default for StreamingJsonParser {
    fn default() -> Self {
        Self::new(PartialFieldPolicy::OmitPendingKey)
    }
}

impl StreamingJsonParser {
    /// Creates a new incremental parser with the specified pending-field policy.
    pub const fn new(policy: PartialFieldPolicy) -> Self {
        Self {
            policy,
            buffer: String::new(),
            committed_pointers: Vec::new(),
        }
    }

    /// Resets internal buffer and committed path state for reuse on a new stream.
    pub fn reset(&mut self) {
        self.buffer.clear();
        self.committed_pointers.clear();
    }

    /// Raw accumulated stream text received so far.
    pub fn buffered_text(&self) -> &str {
        &self.buffer
    }

    /// All RFC 6901 JSON Pointer subtrees that have cleanly closed so far.
    pub fn all_committed_pointers(&self) -> &[String] {
        &self.committed_pointers
    }

    /// Appends `chunk` (which may split mid-token, mid-escape, or inside Markdown ```` ```json ```` preamble)
    /// and returns an immediately parseable [`PartialJsonSnapshot`].
    pub fn feed_chunk(&mut self, chunk: &str) -> PartialJsonSnapshot {
        self.buffer.push_str(chunk);
        let payload = strip_leading_fence_or_preamble(&self.buffer);
        if payload.is_empty() {
            return PartialJsonSnapshot {
                value: None,
                is_complete: false,
                buffered_bytes: self.buffer.len(),
                active_pointer: String::new(),
                newly_committed_pointers: Vec::new(),
            };
        }

        let scan = scan_and_autocomplete(payload, self.policy);
        let mut newly_committed = Vec::new();
        for ptr in scan.closed_pointers {
            if !self.committed_pointers.contains(&ptr) {
                self.committed_pointers.push(ptr.clone());
                newly_committed.push(ptr);
            }
        }

        let parsed = serde_json::from_str::<Value>(&scan.synthesized_json).ok();
        PartialJsonSnapshot {
            is_complete: scan.is_complete && parsed.is_some(),
            value: parsed,
            buffered_bytes: self.buffer.len(),
            active_pointer: scan.active_pointer,
            newly_committed_pointers: newly_committed,
        }
    }
}

struct AutocompleteScan {
    synthesized_json: String,
    is_complete: bool,
    active_pointer: String,
    closed_pointers: Vec<String>,
}

fn strip_leading_fence_or_preamble(raw: &str) -> &str {
    let trimmed = raw.trim_start();
    // Skip leading ```json or ``` fence line if present
    let after_fence = if let Some(rest) = trimmed.strip_prefix("```") {
        rest.find('\n').map_or("", |nl| &rest[nl + 1..])
    } else {
        trimmed
    };
    let clean = after_fence.trim_start();
    // Find start of JSON root (`{`, `[`, `"`, `-`, digit, `t`, `f`, `n`)
    if let Some(first) = clean.chars().next() {
        if matches!(first, '{' | '[' | '"' | '-' | '0'..='9' | 't' | 'f' | 'n') {
            return clean;
        }
    }
    if let Some(idx) = clean.find(['{', '[']) {
        &clean[idx..]
    } else {
        ""
    }
}

fn scan_and_autocomplete(input: &str, policy: PartialFieldPolicy) -> AutocompleteScan {
    let mut out = String::with_capacity(input.len() + 32);
    let mut frames: Vec<FrameKind> = Vec::new();
    let mut closed_pointers: Vec<String> = Vec::new();

    let mut in_string = false;
    let mut string_buf = String::new();
    let mut string_start_out_len = 0_usize;
    let mut escape_pending = false;
    let mut unicode_hex_remaining = 0_u8;
    let mut root_closed = false;

    for ch in input.chars() {
        if root_closed {
            break;
        }

        if in_string {
            if escape_pending {
                escape_pending = false;
                if ch == 'u' {
                    unicode_hex_remaining = 4;
                }
                out.push(ch);
                string_buf.push(ch);
                continue;
            }
            if unicode_hex_remaining > 0 {
                if ch.is_ascii_hexdigit() {
                    unicode_hex_remaining -= 1;
                    out.push(ch);
                    string_buf.push(ch);
                    continue;
                } else {
                    // Pad incomplete `\u` escape before continuing
                    while unicode_hex_remaining > 0 {
                        out.push('0');
                        unicode_hex_remaining -= 1;
                    }
                }
            }
            if ch == '\\' {
                escape_pending = true;
                out.push('\\');
                continue;
            }
            if ch == '"' {
                in_string = false;
                out.push('"');
                if let Some(FrameKind::Object {
                    current_key,
                    reading_key,
                    ..
                }) = frames.last_mut()
                {
                    if *reading_key {
                        *current_key = Some(string_buf.clone());
                        *reading_key = false;
                    } else {
                        closed_pointers.push(build_pointer(&frames));
                    }
                } else if frames.is_empty() {
                    root_closed = true;
                    closed_pointers.push(String::new());
                } else {
                    closed_pointers.push(build_pointer(&frames));
                }
                string_buf.clear();
                continue;
            }
            // Escape raw unescaped control chars encountered mid-stream
            match ch {
                '\n' => out.push_str("\\n"),
                '\r' => out.push_str("\\r"),
                '\t' => out.push_str("\\t"),
                c if (c as u32) < 0x20 => out.push(' '),
                c => {
                    out.push(c);
                    string_buf.push(c);
                }
            }
            continue;
        }

        // Outside string: stop if trailing ``` Markdown closing fence reached
        if ch == '`' {
            break;
        }

        match ch {
            '"' => {
                in_string = true;
                string_buf.clear();
                string_start_out_len = out.len();
                if let Some(FrameKind::Object {
                    current_key,
                    reading_key,
                    saw_colon,
                }) = frames.last_mut()
                {
                    if !*saw_colon && current_key.is_none() {
                        *reading_key = true;
                    }
                }
                out.push('"');
            }
            '{' => {
                out.push('{');
                frames.push(FrameKind::Object {
                    current_key: None,
                    reading_key: false,
                    saw_colon: false,
                });
            }
            '[' => {
                out.push('[');
                frames.push(FrameKind::Array { next_index: 0 });
            }
            ':' => {
                out.push(':');
                if let Some(FrameKind::Object { saw_colon, .. }) = frames.last_mut() {
                    *saw_colon = true;
                }
            }
            ',' => {
                out.push(',');
                match frames.last_mut() {
                    Some(FrameKind::Object {
                        current_key,
                        reading_key,
                        saw_colon,
                    }) => {
                        *current_key = None;
                        *reading_key = false;
                        *saw_colon = false;
                    }
                    Some(FrameKind::Array { next_index }) => {
                        *next_index += 1;
                    }
                    None => {}
                }
            }
            '}' => {
                trim_trailing_comma(&mut out);
                out.push('}');
                if !frames.is_empty() {
                    frames.pop();
                    let closed_ptr = build_pointer(&frames);
                    closed_pointers.push(closed_ptr);
                    if frames.is_empty() {
                        root_closed = true;
                    }
                }
            }
            ']' => {
                trim_trailing_comma(&mut out);
                out.push(']');
                if !frames.is_empty() {
                    frames.pop();
                    let closed_ptr = build_pointer(&frames);
                    closed_pointers.push(closed_ptr);
                    if frames.is_empty() {
                        root_closed = true;
                    }
                }
            }
            c if c.is_ascii_whitespace() => {
                out.push(c);
            }
            other => {
                out.push(other);
            }
        }
    }

    let active_pointer = build_pointer(&frames);

    if root_closed {
        return AutocompleteScan {
            synthesized_json: out,
            is_complete: true,
            active_pointer,
            closed_pointers,
        };
    }

    // --- Autocomplete open stream tail ---
    if in_string {
        if escape_pending {
            // Drop trailing孤立 `\`
            out.pop();
        } else {
            while unicode_hex_remaining > 0 {
                out.push('0');
                unicode_hex_remaining -= 1;
            }
        }
        out.push('"');

        // If we were mid-way through typing an object KEY (`{"user_na`), handle per policy!
        if let Some(FrameKind::Object {
            reading_key: true, ..
        }) = frames.last()
        {
            match policy {
                PartialFieldPolicy::OmitPendingKey => {
                    out.truncate(string_start_out_len);
                    trim_trailing_comma(&mut out);
                }
                PartialFieldPolicy::NullPlaceholderForPendingKey => {
                    out.push_str(":null");
                }
            }
        }
    } else {
        complete_dangling_scalar_or_key(&mut out, &frames, policy);
    }

    // Close all remaining open `{` and `[` frames in LIFO order.
    let is_complete = frames.is_empty() && !in_string && is_self_contained_scalar(out.trim());
    while let Some(frame) = frames.pop() {
        trim_trailing_comma(&mut out);
        match frame {
            FrameKind::Object { .. } => out.push('}'),
            FrameKind::Array { .. } => out.push(']'),
        }
    }

    AutocompleteScan {
        synthesized_json: out,
        is_complete,
        active_pointer,
        closed_pointers,
    }
}

fn complete_dangling_scalar_or_key(
    out: &mut String,
    frames: &[FrameKind],
    policy: PartialFieldPolicy,
) {
    let trimmed_len = out.trim_end().len();
    out.truncate(trimmed_len);

    // Check if inside an object right after `"key"` (missing `:value`) or `"key":` (missing `value`).
    if let Some(FrameKind::Object {
        current_key: Some(_),
        saw_colon,
        ..
    }) = frames.last()
    {
        if !*saw_colon && out.ends_with('"') {
            match policy {
                PartialFieldPolicy::OmitPendingKey => {
                    rewind_last_quoted_key(out);
                    trim_trailing_comma(out);
                    return;
                }
                PartialFieldPolicy::NullPlaceholderForPendingKey => {
                    out.push_str(":null");
                    return;
                }
            }
        }
        if *saw_colon && out.ends_with(':') {
            match policy {
                PartialFieldPolicy::OmitPendingKey => {
                    out.pop(); // pop ':'
                    let len2 = out.trim_end().len();
                    out.truncate(len2);
                    rewind_last_quoted_key(out);
                    trim_trailing_comma(out);
                    return;
                }
                PartialFieldPolicy::NullPlaceholderForPendingKey => {
                    out.push_str("null");
                    return;
                }
            }
        }
    }

    trim_trailing_comma(out);

    // Check trailing identifier/number token (e.g. `tru`, `fals`, `nul`, `-`, `12.`, `1e+`)
    let token_start = out
        .rfind(|c: char| matches!(c, '{' | '[' | ':' | ',' | ' ' | '\n' | '\t' | '\r'))
        .map_or(0, |idx| idx + 1);
    let tail = &out[token_start..];
    if tail.is_empty() {
        return;
    }

    if "true".starts_with(tail) && tail != "true" {
        out.truncate(token_start);
        out.push_str("true");
    } else if "false".starts_with(tail) && tail != "false" {
        out.truncate(token_start);
        out.push_str("false");
    } else if "null".starts_with(tail) && tail != "null" {
        out.truncate(token_start);
        out.push_str("null");
    } else if tail == "-" {
        out.push('0');
    } else if tail.ends_with('.') || tail.ends_with('e') || tail.ends_with('E') || tail.ends_with('+') || tail.ends_with('-') {
        out.push('0');
    }
}

fn rewind_last_quoted_key(out: &mut String) {
    if !out.ends_with('"') {
        return;
    }
    let bytes = out.as_bytes();
    let mut idx = bytes.len() - 1;
    while idx > 0 {
        idx -= 1;
        if bytes[idx] == b'"' {
            let mut slashes = 0_usize;
            let mut k = idx;
            while k > 0 && bytes[k - 1] == b'\\' {
                slashes += 1;
                k -= 1;
            }
            if slashes % 2 == 0 {
                out.truncate(idx);
                let clean = out.trim_end().len();
                out.truncate(clean);
                return;
            }
        }
    }
}

fn trim_trailing_comma(out: &mut String) {
    let trimmed = out.trim_end().len();
    if trimmed > 0 && out.as_bytes()[trimmed - 1] == b',' {
        out.truncate(trimmed - 1);
    }
}

fn is_self_contained_scalar(s: &str) -> bool {
    matches!(s, "true" | "false" | "null")
        || (s.starts_with('"') && s.ends_with('"') && s.len() >= 2)
}

fn build_pointer(frames: &[FrameKind]) -> String {
    let mut ptr = String::new();
    for frame in frames {
        match frame {
            FrameKind::Object {
                current_key: Some(k),
                ..
            } => {
                ptr.push('/');
                ptr.push_str(&escape_json_pointer_token(k));
            }
            FrameKind::Object {
                current_key: None, ..
            } => {}
            FrameKind::Array { next_index } => {
                ptr.push('/');
                ptr.push_str(&next_index.to_string());
            }
        }
    }
    ptr
}
