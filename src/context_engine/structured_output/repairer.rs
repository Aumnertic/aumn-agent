//! Malformed LLM JSON Auto-Repair Engine.
//!
//! Deterministically repairs broken LLM JSON outputs into valid RFC 8259 JSON while emitting
//! an explicit [`RepairAction`] audit log:
//! - Strips `//` line comments and `/* ... */` block comments outside strings.
//! - Removes trailing commas before `}` / `]` and inserts missing commas between adjacent items.
//! - Converts Python/JS literals (`True` -> `true`, `False` -> `false`, `None`/`undefined`/`NaN` -> `null`).
//! - Converts unquoted object keys (`{foo_bar: 1}`) and single-quoted strings (`'hello "world"'`).
//! - Escapes unescaped inner double quotes (`{"msg": "called "main" fn", "ok": true}`), raw newlines/tabs,
//!   and invalid backslash sequences (`\'`, `\s`) inside strings via structural lookahead!
//! - Reconciles truncated or mismatched closing brackets/braces (`{` / `[` stack balancing).

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_engine::{ContextEngineError, Result};

/// Individual deterministic repair transformation recorded during [`MalformedJsonRepairer::repair`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RepairAction {
    StrippedComment,
    RemovedTrailingComma,
    InsertedMissingComma,
    ConvertedSingleQuotedString,
    QuotedUnquotedKey { key: String },
    NormalizedPythonOrJsLiteral { from: String, to: String },
    EscapedInnerDoubleQuote,
    EscapedRawControlChar,
    EscapedInvalidBackslash,
    ClosedTruncatedString,
    ClosedTruncatedContainer { closer: char },
    PrunedStrayClosingDelimiter { delimiter: char },
}

/// Repaired JSON string, parsed [`Value`], and transparent audit trail.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct JsonRepairOutcome {
    pub repaired_json: String,
    pub parsed_value: Value,
    pub actions: Vec<RepairAction>,
}

impl JsonRepairOutcome {
    /// Returns true if the input required zero repair mutations.
    pub fn was_already_valid(&self) -> bool {
        self.actions.is_empty()
    }
}

/// Stateless auto-repairer turning malformed LLM JSON into RFC 8259 compliant `serde_json::Value`.
#[derive(Debug, Clone, Default)]
pub struct MalformedJsonRepairer;

impl MalformedJsonRepairer {
    /// Repairs `raw_json_candidate` and parses it into a [`JsonRepairOutcome`].
    pub fn repair(&self, raw_json_candidate: &str) -> Result<JsonRepairOutcome> {
        let trimmed = raw_json_candidate.trim();
        if let Ok(valid) = serde_json::from_str::<Value>(trimmed) {
            return Ok(JsonRepairOutcome {
                repaired_json: trimmed.to_owned(),
                parsed_value: valid,
                actions: Vec::new(),
            });
        }

        let mut actions = Vec::new();
        let chars: Vec<char> = trimmed.chars().collect();
        let repaired = repair_char_stream(&chars, &mut actions);

        let parsed_value = serde_json::from_str::<Value>(&repaired).map_err(|e| {
            ContextEngineError::SerializationError {
                reason: format!("auto-repair unable to recover valid JSON: {e}"),
            }
        })?;

        Ok(JsonRepairOutcome {
            repaired_json: repaired,
            parsed_value,
            actions,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerState {
    ObjectExpectKeyOrEnd,
    ObjectExpectColon,
    ObjectExpectValue,
    ObjectExpectCommaOrEnd,
    ArrayExpectValueOrEnd,
    ArrayExpectCommaOrEnd,
}

fn repair_char_stream(chars: &[char], actions: &mut Vec<RepairAction>) -> String {
    let n = chars.len();
    let mut out = String::with_capacity(n + 32);
    let mut stack: Vec<ContainerState> = Vec::new();
    let mut root_value_emitted = false;
    let mut i = 0_usize;

    while i < n {
        let ch = chars[i];

        // 1. Skip whitespace
        if ch.is_ascii_whitespace() {
            out.push(ch);
            i += 1;
            continue;
        }

        // 2. Strip `//` line comments and `/* ... */` block comments outside strings
        if ch == '/' && i + 1 < n && chars[i + 1] == '/' {
            actions.push(RepairAction::StrippedComment);
            i += 2;
            while i < n && chars[i] != '\n' {
                i += 1;
            }
            continue;
        }
        if ch == '/' && i + 1 < n && chars[i + 1] == '*' {
            actions.push(RepairAction::StrippedComment);
            i += 2;
            while i + 1 < n && !(chars[i] == '*' && chars[i + 1] == '/') {
                i += 1;
            }
            i = (i + 2).min(n);
            continue;
        }

        // 3. Structural closing delimiters `}` and `]`
        if ch == '}' || ch == ']' {
            let expected_obj = matches!(
                stack.last(),
                Some(
                    ContainerState::ObjectExpectKeyOrEnd
                        | ContainerState::ObjectExpectCommaOrEnd
                        | ContainerState::ObjectExpectValue
                )
            );
            let expected_arr = matches!(
                stack.last(),
                Some(ContainerState::ArrayExpectValueOrEnd | ContainerState::ArrayExpectCommaOrEnd)
            );

            if (ch == '}' && expected_obj) || (ch == ']' && expected_arr) {
                if strip_trailing_comma(&mut out) {
                    actions.push(RepairAction::RemovedTrailingComma);
                }
                // If an object had `"key":` right before `}`, inject `null` so it parses cleanly.
                if matches!(stack.last(), Some(ContainerState::ObjectExpectValue)) {
                    out.push_str("null");
                }
                out.push(ch);
                stack.pop();
                mark_value_completed(&mut stack, &mut root_value_emitted);
                i += 1;
                continue;
            }

            // Mismatched or extra stray closing delimiter -> drop it!
            actions.push(RepairAction::PrunedStrayClosingDelimiter { delimiter: ch });
            i += 1;
            continue;
        }

        // 4. Colon `:`
        if ch == ':' {
            out.push(':');
            if let Some(top) = stack.last_mut() {
                if matches!(
                    *top,
                    ContainerState::ObjectExpectColon | ContainerState::ObjectExpectKeyOrEnd
                ) {
                    *top = ContainerState::ObjectExpectValue;
                }
            }
            i += 1;
            continue;
        }

        // 5. Comma `,`
        if ch == ',' {
            // Guard against duplicate consecutive commas `,,` or leading comma `[,`
            let trimmed_tail = out.trim_end();
            if trimmed_tail.ends_with(',')
                || trimmed_tail.ends_with('[')
                || trimmed_tail.ends_with('{')
            {
                actions.push(RepairAction::RemovedTrailingComma);
                i += 1;
                continue;
            }
            out.push(',');
            match stack.last_mut() {
                Some(
                    top @ (ContainerState::ObjectExpectCommaOrEnd
                    | ContainerState::ObjectExpectKeyOrEnd),
                ) => {
                    *top = ContainerState::ObjectExpectKeyOrEnd;
                }
                Some(
                    top @ (ContainerState::ArrayExpectCommaOrEnd
                    | ContainerState::ArrayExpectValueOrEnd),
                ) => {
                    *top = ContainerState::ArrayExpectValueOrEnd;
                }
                _ => {}
            }
            i += 1;
            continue;
        }

        // Before starting a new key or value, check if a comma was omitted between adjacent entries!
        match stack.last_mut() {
            Some(top @ ContainerState::ObjectExpectCommaOrEnd) => {
                out.push(',');
                actions.push(RepairAction::InsertedMissingComma);
                *top = ContainerState::ObjectExpectKeyOrEnd;
            }
            Some(top @ ContainerState::ArrayExpectCommaOrEnd) => {
                out.push(',');
                actions.push(RepairAction::InsertedMissingComma);
                *top = ContainerState::ArrayExpectValueOrEnd;
            }
            _ => {}
        }

        // 6. Opening `{` or `[`
        if ch == '{' {
            out.push('{');
            stack.push(ContainerState::ObjectExpectKeyOrEnd);
            i += 1;
            continue;
        }
        if ch == '[' {
            out.push('[');
            stack.push(ContainerState::ArrayExpectValueOrEnd);
            i += 1;
            continue;
        }

        // 7. Double-quoted string literal (with unescaped inner-quote lookahead!)
        if ch == '"' {
            let expecting_key =
                matches!(stack.last(), Some(ContainerState::ObjectExpectKeyOrEnd));
            i = consume_and_repair_double_quoted_string(chars, i, expecting_key, &mut out, actions);
            advance_after_string_or_key(&mut stack, expecting_key, &mut root_value_emitted);
            continue;
        }

        // 8. Single-quoted string literal `'...'`
        if ch == '\'' {
            let expecting_key =
                matches!(stack.last(), Some(ContainerState::ObjectExpectKeyOrEnd));
            actions.push(RepairAction::ConvertedSingleQuotedString);
            i = consume_single_quoted_as_double(chars, i, &mut out, actions);
            advance_after_string_or_key(&mut stack, expecting_key, &mut root_value_emitted);
            continue;
        }

        // 9. Identifier / unquoted key / Python or JS keyword (`True`, `False`, `None`, `undefined`, `NaN`, `Infinity`)
        if ch.is_ascii_alphabetic() || ch == '_' || ch == '$' {
            let start = i;
            while i < n
                && (chars[i].is_ascii_alphanumeric() || matches!(chars[i], '_' | '-' | '$' | '.'))
            {
                i += 1;
            }
            let ident: String = chars[start..i].iter().collect();
            let expecting_key =
                matches!(stack.last(), Some(ContainerState::ObjectExpectKeyOrEnd));

            if expecting_key {
                actions.push(RepairAction::QuotedUnquotedKey { key: ident.clone() });
                out.push('"');
                out.push_str(&ident.replace('"', "\\\""));
                out.push('"');
                if let Some(top) = stack.last_mut() {
                    *top = ContainerState::ObjectExpectColon;
                }
            } else {
                match ident.as_str() {
                    "true" | "false" | "null" => out.push_str(&ident),
                    "True" | "TRUE" => {
                        actions.push(RepairAction::NormalizedPythonOrJsLiteral {
                            from: ident,
                            to: "true".to_owned(),
                        });
                        out.push_str("true");
                    }
                    "False" | "FALSE" => {
                        actions.push(RepairAction::NormalizedPythonOrJsLiteral {
                            from: ident,
                            to: "false".to_owned(),
                        });
                        out.push_str("false");
                    }
                    "None" | "NULL" | "undefined" | "NaN" | "Infinity" => {
                        actions.push(RepairAction::NormalizedPythonOrJsLiteral {
                            from: ident,
                            to: "null".to_owned(),
                        });
                        out.push_str("null");
                    }
                    other => {
                        // Unquoted string value fallback -> wrap in quotes!
                        actions.push(RepairAction::QuotedUnquotedKey {
                            key: other.to_owned(),
                        });
                        out.push('"');
                        out.push_str(other);
                        out.push('"');
                    }
                }
                mark_value_completed(&mut stack, &mut root_value_emitted);
            }
            continue;
        }

        // 10. Numeric literal (`-`, `+`, `0..=9`, `.`)
        if ch.is_ascii_digit() || matches!(ch, '-' | '+' | '.') {
            let start = i;
            if ch == '+' {
                // Leading `+42` is invalid in RFC 8259 -> drop `+`
                i += 1;
            } else if ch == '.' {
                // Leading `.5` -> `0.5`
                out.push('0');
            }
            let num_start = i;
            while i < n
                && (chars[i].is_ascii_digit()
                    || matches!(chars[i], '.' | 'e' | 'E' | '+' | '-'))
            {
                if i > num_start && matches!(chars[i], '+' | '-') && !matches!(chars[i - 1], 'e' | 'E')
                {
                    break;
                }
                i += 1;
            }
            let raw_num: String = chars[num_start..i].iter().collect();
            if raw_num.is_empty() || raw_num == "-" {
                out.push('0');
            } else {
                out.push_str(&raw_num);
                if raw_num.ends_with('.') {
                    out.push('0');
                }
            }
            if i == start {
                i += 1;
            }
            mark_value_completed(&mut stack, &mut root_value_emitted);
            continue;
        }

        // Skip any other unexpected stray non-JSON symbol outside strings
        i += 1;
    }

    // Close any remaining unclosed containers at EOF.
    while let Some(top) = stack.pop() {
        if strip_trailing_comma(&mut out) {
            actions.push(RepairAction::RemovedTrailingComma);
        }
        match top {
            ContainerState::ObjectExpectColon => {
                out.push_str(":null}");
                actions.push(RepairAction::ClosedTruncatedContainer { closer: '}' });
            }
            ContainerState::ObjectExpectValue => {
                out.push_str("null}");
                actions.push(RepairAction::ClosedTruncatedContainer { closer: '}' });
            }
            ContainerState::ObjectExpectKeyOrEnd | ContainerState::ObjectExpectCommaOrEnd => {
                out.push('}');
                actions.push(RepairAction::ClosedTruncatedContainer { closer: '}' });
            }
            ContainerState::ArrayExpectValueOrEnd | ContainerState::ArrayExpectCommaOrEnd => {
                out.push(']');
                actions.push(RepairAction::ClosedTruncatedContainer { closer: ']' });
            }
        }
    }

    out
}

fn consume_and_repair_double_quoted_string(
    chars: &[char],
    start_quote_idx: usize,
    expecting_key: bool,
    out: &mut String,
    actions: &mut Vec<RepairAction>,
) -> usize {
    let n = chars.len();
    out.push('"');
    let mut i = start_quote_idx + 1;

    while i < n {
        let ch = chars[i];
        if ch == '\\' {
            if i + 1 >= n {
                // Dangling trailing backslash before EOF
                actions.push(RepairAction::EscapedInvalidBackslash);
                out.push_str("\\\\");
                i += 1;
                break;
            }
            let next = chars[i + 1];
            if matches!(next, '"' | '\\' | '/' | 'b' | 'f' | 'n' | 'r' | 't') {
                out.push('\\');
                out.push(next);
                i += 2;
                continue;
            }
            if next == 'u'
                && i + 5 < n
                && chars[i + 2..=i + 5].iter().all(char::is_ascii_hexdigit)
            {
                out.push_str("\\u");
                for &hc in &chars[i + 2..=i + 5] {
                    out.push(hc);
                }
                i += 6;
                continue;
            }
            if next == '\'' {
                // `\'` is invalid in JSON -> emit literal `'`
                actions.push(RepairAction::EscapedInvalidBackslash);
                out.push('\'');
                i += 2;
                continue;
            }
            // Windows path or invalid regex escape like `\s` or `\U` -> double the backslash!
            actions.push(RepairAction::EscapedInvalidBackslash);
            out.push_str("\\\\");
            i += 1;
            continue;
        }

        if ch == '"' {
            if is_structural_closing_quote(chars, i + 1, expecting_key) {
                out.push('"');
                return i + 1;
            }
            // Inner unescaped double quote inside prose! Escape it as `\"`.
            actions.push(RepairAction::EscapedInnerDoubleQuote);
            out.push_str("\\\"");
            i += 1;
            continue;
        }

        match ch {
            '\n' => {
                actions.push(RepairAction::EscapedRawControlChar);
                out.push_str("\\n");
            }
            '\r' => {
                actions.push(RepairAction::EscapedRawControlChar);
                out.push_str("\\r");
            }
            '\t' => {
                actions.push(RepairAction::EscapedRawControlChar);
                out.push_str("\\t");
            }
            c if (c as u32) < 0x20 => {
                actions.push(RepairAction::EscapedRawControlChar);
                out.push(' ');
            }
            c => out.push(c),
        }
        i += 1;
    }

    // Reached EOF without closing quote!
    actions.push(RepairAction::ClosedTruncatedString);
    out.push('"');
    i
}

/// Lookahead heuristic deciding whether `"` at `after_quote_idx - 1` terminates the JSON string
/// or is an unescaped inner quote inside prose (e.g. `{"msg": "He said "hi" today", "ok": true}`).
fn is_structural_closing_quote(chars: &[char], mut look: usize, expecting_key: bool) -> bool {
    let n = chars.len();
    while look < n && chars[look].is_ascii_whitespace() {
        look += 1;
    }
    if look >= n {
        return true;
    }
    let next = chars[look];
    if expecting_key {
        return next == ':';
    }
    match next {
        '}' | ']' => true,
        '/' if look + 1 < n && matches!(chars[look + 1], '/' | '*') => true,
        ',' => {
            // Confirm what follows `,` looks like the start of the next JSON key, value, or container close
            // rather than English prose like `"Hello", she whispered, "world"`!
            let mut k = look + 1;
            while k < n && chars[k].is_ascii_whitespace() {
                k += 1;
            }
            if k >= n {
                return true;
            }
            matches!(
                chars[k],
                '"' | '\'' | '{' | '[' | '}' | ']' | '-' | '0'..='9'
            ) || looks_like_json_key_or_literal(chars, k)
        }
        _ => false,
    }
}

fn looks_like_json_key_or_literal(chars: &[char], start: usize) -> bool {
    let n = chars.len();
    let mut k = start;
    while k < n && (chars[k].is_ascii_alphanumeric() || chars[k] == '_') {
        k += 1;
    }
    if k == start {
        return false;
    }
    let word: String = chars[start..k].iter().collect();
    if matches!(
        word.as_str(),
        "true" | "false" | "null" | "True" | "False" | "None" | "undefined"
    ) {
        return true;
    }
    while k < n && chars[k].is_ascii_whitespace() {
        k += 1;
    }
    k < n && chars[k] == ':'
}

fn consume_single_quoted_as_double(
    chars: &[char],
    start_idx: usize,
    out: &mut String,
    actions: &mut Vec<RepairAction>,
) -> usize {
    let n = chars.len();
    out.push('"');
    let mut i = start_idx + 1;

    while i < n {
        let ch = chars[i];
        if ch == '\\' && i + 1 < n {
            let next = chars[i + 1];
            if next == '\'' {
                out.push('\'');
            } else if next == '"' {
                out.push_str("\\\"");
            } else {
                out.push('\\');
                out.push(next);
            }
            i += 2;
            continue;
        }
        if ch == '\'' {
            out.push('"');
            return i + 1;
        }
        if ch == '"' {
            out.push_str("\\\"");
        } else if ch == '\n' {
            actions.push(RepairAction::EscapedRawControlChar);
            out.push_str("\\n");
        } else if ch == '\r' {
            out.push_str("\\r");
        } else if ch == '\t' {
            out.push_str("\\t");
        } else {
            out.push(ch);
        }
        i += 1;
    }
    actions.push(RepairAction::ClosedTruncatedString);
    out.push('"');
    i
}

fn advance_after_string_or_key(
    stack: &mut [ContainerState],
    expecting_key: bool,
    root_value_emitted: &mut bool,
) {
    if expecting_key {
        if let Some(top) = stack.last_mut() {
            *top = ContainerState::ObjectExpectColon;
        }
    } else {
        mark_value_completed(stack, root_value_emitted);
    }
}

fn mark_value_completed(stack: &mut [ContainerState], root_value_emitted: &mut bool) {
    match stack.last_mut() {
        Some(top @ (ContainerState::ObjectExpectValue | ContainerState::ObjectExpectColon)) => {
            *top = ContainerState::ObjectExpectCommaOrEnd;
        }
        Some(top @ ContainerState::ArrayExpectValueOrEnd) => {
            *top = ContainerState::ArrayExpectCommaOrEnd;
        }
        None => {
            *root_value_emitted = true;
        }
        _ => {}
    }
}

fn strip_trailing_comma(out: &mut String) -> bool {
    let trimmed_len = out.trim_end().len();
    if trimmed_len > 0 && out.as_bytes()[trimmed_len - 1] == b',' {
        let trailing_ws = out[trimmed_len..].to_owned();
        out.truncate(trimmed_len - 1);
        out.push_str(&trailing_ws);
        true
    } else {
        false
    }
}
