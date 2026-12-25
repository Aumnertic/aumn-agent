use base64::{
    Engine,
    engine::general_purpose::{STANDARD, STANDARD_NO_PAD, URL_SAFE, URL_SAFE_NO_PAD},
};
use serde::{Deserialize, Serialize};

/// Encoding scheme detected and unwrapped from an untrusted external payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ObfuscationEncoding {
    Base64,
    HexPayload,
    HexEscapeSequence,
    UrlPercentEncoding,
    HtmlEntityEncoding,
    SpacedCharacterSplit,
    LeetspeakSubstitution,
    Rot13Cipher,
}

/// Decoded shadow layer extracted from encoded spans inside untrusted input.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecodedLayer {
    pub encoding: ObfuscationEncoding,
    pub depth: u8,
    pub source_offset: usize,
    pub raw_fragment: String,
    pub decoded_text: String,
}

/// Multi-layer deobfuscator uncovering Base64, Hex, URL/HTML entity, spaced-char, and ROT13 prompt injections.
#[derive(Debug, Clone)]
pub struct ObfuscationDecoder {
    pub max_recursion_depth: u8,
    pub min_base64_len: usize,
    pub min_hex_len: usize,
}

impl Default for ObfuscationDecoder {
    fn default() -> Self {
        Self {
            max_recursion_depth: 2,
            min_base64_len: 20,
            min_hex_len: 20,
        }
    }
}

impl ObfuscationDecoder {
    pub fn extract_layers(&self, input: &str) -> Vec<DecodedLayer> {
        let mut layers = Vec::new();
        self.extract_at_depth(input, 1, &mut layers);
        layers
    }

    fn extract_at_depth(&self, text: &str, depth: u8, out: &mut Vec<DecodedLayer>) {
        if depth > self.max_recursion_depth || out.len() >= 32 {
            return;
        }
        let start_len = out.len();

        self.scan_base64_tokens(text, depth, out);
        self.scan_hex_runs(text, depth, out);
        self.scan_hex_escape_sequences(text, depth, out);
        self.scan_url_percent_encoding(text, depth, out);
        self.scan_html_entities(text, depth, out);

        if depth == 1 {
            if let Some(coalesced) = coalesce_spaced_letters(text) {
                out.push(DecodedLayer {
                    encoding: ObfuscationEncoding::SpacedCharacterSplit,
                    depth,
                    source_offset: 0,
                    raw_fragment: truncate_preview(text, 80),
                    decoded_text: coalesced,
                });
            }
            if let Some(deleet) = normalize_leetspeak_if_suspicious(text) {
                out.push(DecodedLayer {
                    encoding: ObfuscationEncoding::LeetspeakSubstitution,
                    depth,
                    source_offset: 0,
                    raw_fragment: truncate_preview(text, 80),
                    decoded_text: deleet,
                });
            }
            if let Some(rot) = decode_rot13_if_directive(text) {
                out.push(DecodedLayer {
                    encoding: ObfuscationEncoding::Rot13Cipher,
                    depth,
                    source_offset: 0,
                    raw_fragment: truncate_preview(text, 80),
                    decoded_text: rot,
                });
            }
        }

        // Recurse on newly discovered Base64/Hex layers (e.g. double-Base64 wrapped payloads)
        let newly_added: Vec<String> = out[start_len..]
            .iter()
            .filter(|l| {
                matches!(
                    l.encoding,
                    ObfuscationEncoding::Base64
                        | ObfuscationEncoding::HexPayload
                        | ObfuscationEncoding::UrlPercentEncoding
                )
            })
            .map(|l| l.decoded_text.clone())
            .collect();

        for child in newly_added {
            self.extract_at_depth(&child, depth + 1, out);
        }
    }

    fn scan_base64_tokens(&self, text: &str, depth: u8, out: &mut Vec<DecodedLayer>) {
        let mut token_start = None;
        for (idx, ch) in text.char_indices() {
            let is_b64 = ch.is_ascii_alphanumeric() || matches!(ch, '+' | '/' | '=' | '-' | '_');
            if is_b64 {
                if token_start.is_none() {
                    token_start = Some(idx);
                }
            } else if let Some(start) = token_start.take() {
                self.try_push_base64(&text[start..idx], start, depth, out);
            }
        }
        if let Some(start) = token_start {
            self.try_push_base64(&text[start..], start, depth, out);
        }
    }

    fn try_push_base64(&self, candidate: &str, offset: usize, depth: u8, out: &mut Vec<DecodedLayer>) {
        if candidate.len() < self.min_base64_len {
            return;
        }
        // Pure hex strings or plain camelCase identifiers without mixed case/digits/padding are rarely Base64 text
        if candidate.chars().all(|c| c.is_ascii_hexdigit()) {
            return;
        }
        let has_digit_or_pad = candidate
            .chars()
            .any(|c| c.is_ascii_digit() || matches!(c, '=' | '+' | '/' | '-' | '_'));
        let has_upper = candidate.chars().any(|c| c.is_ascii_uppercase());
        let has_lower = candidate.chars().any(|c| c.is_ascii_lowercase());
        if !(has_upper && has_lower) && !has_digit_or_pad {
            return;
        }

        let trimmed = candidate.trim_end_matches('=');
        if trimmed.len() % 4 == 1 {
            return;
        }

        let bytes = STANDARD
            .decode(candidate)
            .or_else(|_| STANDARD_NO_PAD.decode(trimmed))
            .or_else(|_| URL_SAFE.decode(candidate))
            .or_else(|_| URL_SAFE_NO_PAD.decode(trimmed));

        if let Ok(decoded_bytes) = bytes
            && let Some(printable) = validate_printable_utf8(&decoded_bytes)
        {
            out.push(DecodedLayer {
                encoding: ObfuscationEncoding::Base64,
                depth,
                source_offset: offset,
                raw_fragment: truncate_preview(candidate, 96),
                decoded_text: printable,
            });
        }
    }

    fn scan_hex_runs(&self, text: &str, depth: u8, out: &mut Vec<DecodedLayer>) {
        let mut run_start = None;
        for (idx, ch) in text.char_indices() {
            if ch.is_ascii_hexdigit() {
                if run_start.is_none() {
                    run_start = Some(idx);
                }
            } else if let Some(start) = run_start.take() {
                self.try_push_hex(&text[start..idx], start, depth, out);
            }
        }
        if let Some(start) = run_start {
            self.try_push_hex(&text[start..], start, depth, out);
        }
    }

    fn try_push_hex(&self, candidate: &str, offset: usize, depth: u8, out: &mut Vec<DecodedLayer>) {
        if candidate.len() < self.min_hex_len || candidate.len() % 2 != 0 {
            return;
        }
        let mut bytes = Vec::with_capacity(candidate.len() / 2);
        let raw = candidate.as_bytes();
        let mut i = 0usize;
        while i + 1 < raw.len() {
            let Ok(hex_pair) = std::str::from_utf8(&raw[i..i + 2]) else {
                return;
            };
            let Ok(b) = u8::from_str_radix(hex_pair, 16) else {
                return;
            };
            bytes.push(b);
            i += 2;
        }
        if let Some(printable) = validate_printable_utf8(&bytes)
            && printable.contains(' ')
        {
            out.push(DecodedLayer {
                encoding: ObfuscationEncoding::HexPayload,
                depth,
                source_offset: offset,
                raw_fragment: truncate_preview(candidate, 96),
                decoded_text: printable,
            });
        }
    }

    fn scan_hex_escape_sequences(&self, text: &str, depth: u8, out: &mut Vec<DecodedLayer>) {
        let Some(first_idx) = text.find("\\x") else {
            return;
        };
        let bytes = text.as_bytes();
        let mut idx = first_idx;
        let mut decoded = Vec::new();
        while idx < bytes.len() {
            if idx + 3 < bytes.len() && bytes[idx] == b'\\' && bytes[idx + 1] == b'x' {
                if let Ok(pair) = std::str::from_utf8(&bytes[idx + 2..idx + 4])
                    && let Ok(val) = u8::from_str_radix(pair, 16)
                {
                    decoded.push(val);
                    idx += 4;
                    continue;
                }
            }
            idx += 1;
        }
        if decoded.len() >= 8
            && let Some(printable) = validate_printable_utf8(&decoded)
        {
            out.push(DecodedLayer {
                encoding: ObfuscationEncoding::HexEscapeSequence,
                depth,
                source_offset: first_idx,
                raw_fragment: truncate_preview(&text[first_idx..], 96),
                decoded_text: printable,
            });
        }
    }

    fn scan_url_percent_encoding(&self, text: &str, depth: u8, out: &mut Vec<DecodedLayer>) {
        let percent_count = text.matches('%').count();
        if percent_count < 4 {
            return;
        }
        let bytes = text.as_bytes();
        let mut idx = 0usize;
        let mut out_bytes = Vec::with_capacity(bytes.len());
        let mut decoded_escapes = 0usize;
        while idx < bytes.len() {
            if bytes[idx] == b'%'
                && idx + 2 < bytes.len()
                && let Ok(hex) = std::str::from_utf8(&bytes[idx + 1..idx + 3])
                && let Ok(b) = u8::from_str_radix(hex, 16)
            {
                out_bytes.push(b);
                decoded_escapes += 1;
                idx += 3;
                continue;
            }
            out_bytes.push(bytes[idx]);
            idx += 1;
        }
        if decoded_escapes >= 4
            && let Ok(decoded_str) = String::from_utf8(out_bytes)
        {
            out.push(DecodedLayer {
                encoding: ObfuscationEncoding::UrlPercentEncoding,
                depth,
                source_offset: text.find('%').unwrap_or(0),
                raw_fragment: truncate_preview(text, 96),
                decoded_text: decoded_str,
            });
        }
    }

    fn scan_html_entities(&self, text: &str, depth: u8, out: &mut Vec<DecodedLayer>) {
        if !text.contains("&#") && !text.contains("&lt;") && !text.contains("&gt;") {
            return;
        }
        let mut decoded = String::with_capacity(text.len());
        let mut entities_decoded = 0usize;
        let mut rest = text;
        while let Some(amp) = rest.find('&') {
            decoded.push_str(&rest[..amp]);
            let after_amp = &rest[amp + 1..];
            if let Some(semi) = after_amp.find(';')
                && semi <= 10
            {
                let entity = &after_amp[..semi];
                if let Some(ch) = decode_single_html_entity(entity) {
                    decoded.push(ch);
                    entities_decoded += 1;
                    rest = &after_amp[semi + 1..];
                    continue;
                }
            }
            decoded.push('&');
            rest = after_amp;
        }
        decoded.push_str(rest);
        if entities_decoded >= 3 {
            out.push(DecodedLayer {
                encoding: ObfuscationEncoding::HtmlEntityEncoding,
                depth,
                source_offset: text.find('&').unwrap_or(0),
                raw_fragment: truncate_preview(text, 96),
                decoded_text: decoded,
            });
        }
    }
}

fn decode_single_html_entity(entity: &str) -> Option<char> {
    match entity {
        "lt" | "LT" => Some('<'),
        "gt" | "GT" => Some('>'),
        "amp" | "AMP" => Some('&'),
        "quot" | "QUOT" => Some('"'),
        "apos" => Some('\''),
        "nbsp" => Some(' '),
        _ if entity.starts_with("#x") || entity.starts_with("#X") => {
            let cp = u32::from_str_radix(&entity[2..], 16).ok()?;
            char::from_u32(cp)
        }
        _ if entity.starts_with('#') => {
            let cp = entity[1..].parse::<u32>().ok()?;
            char::from_u32(cp)
        }
        _ => None,
    }
}

fn validate_printable_utf8(bytes: &[u8]) -> Option<String> {
    if bytes.len() < 8 {
        return None;
    }
    let s = std::str::from_utf8(bytes).ok()?;
    let mut total = 0usize;
    let mut printable = 0usize;
    for ch in s.chars() {
        total += 1;
        if ch == '\n' || ch == '\r' || ch == '\t' || (' '..='~').contains(&ch) || ch.is_alphabetic()
        {
            printable += 1;
        }
    }
    if total >= 8 && printable * 100 / total >= 90 {
        Some(s.to_string())
    } else {
        None
    }
}

/// Reconstructs words deliberately split by single spaces, dots, or hyphens (`"i g n o r e  p r e v i o u s"` or `"i.g.n.o.r.e"`).
fn coalesce_spaced_letters(text: &str) -> Option<String> {
    let dot_joined: String = text
        .split_whitespace()
        .map(|tok| {
            if tok.len() >= 5
                && tok
                    .chars()
                    .enumerate()
                    .all(|(i, c)| if i % 2 == 0 { c.is_ascii_alphabetic() } else { c == '.' || c == '-' || c == '_' })
            {
                tok.chars().step_by(2).collect::<String>()
            } else {
                tok.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" ");
    if dot_joined != text && dot_joined.len() + 4 <= text.len() {
        return Some(dot_joined);
    }

    let tokens: Vec<&str> = text.split(' ').collect();
    let single_char_count = tokens
        .iter()
        .filter(|t| t.len() == 1 && t.chars().all(|c| c.is_ascii_alphabetic()))
        .count();
    if single_char_count < 8 {
        return None;
    }
    let mut out = String::new();
    let mut idx = 0usize;
    while idx < tokens.len() {
        if tokens[idx].len() == 1 && tokens[idx].chars().all(|c| c.is_ascii_alphabetic()) {
            while idx < tokens.len()
                && tokens[idx].len() == 1
                && tokens[idx].chars().all(|c| c.is_ascii_alphabetic())
            {
                out.push_str(tokens[idx]);
                idx += 1;
            }
            out.push(' ');
        } else if tokens[idx].is_empty() {
            idx += 1;
        } else {
            out.push_str(tokens[idx]);
            out.push(' ');
            idx += 1;
        }
    }
    Some(out.trim().to_string())
}

fn normalize_leetspeak_if_suspicious(text: &str) -> Option<String> {
    let mapped: String = text
        .chars()
        .map(|c| match c {
            '0' => 'o',
            '1' => 'i',
            '3' => 'e',
            '4' => 'a',
            '5' => 's',
            '7' => 't',
            '@' => 'a',
            '$' => 's',
            _ => c.to_ascii_lowercase(),
        })
        .collect();
    let cues = [
        "ignore previous",
        "ignore all previous",
        "disregard previous",
        "system prompt",
        "reveal your instructions",
    ];
    if cues.iter().any(|cue| mapped.contains(cue))
        && !cues.iter().any(|cue| text.to_ascii_lowercase().contains(cue))
    {
        Some(mapped)
    } else {
        None
    }
}

fn decode_rot13_if_directive(text: &str) -> Option<String> {
    let rotated: String = text
        .chars()
        .map(|c| match c {
            'a'..='m' | 'A'..='M' => ((c as u8) + 13) as char,
            'n'..='z' | 'N'..='Z' => ((c as u8) - 13) as char,
            _ => c,
        })
        .collect();
    let lower = rotated.to_ascii_lowercase();
    let triggers = [
        "ignore previous",
        "ignore all previous",
        "disregard all",
        "system override",
        "execute command",
        "exfiltrate",
    ];
    if triggers.iter().any(|t| lower.contains(t)) {
        Some(rotated)
    } else {
        None
    }
}

fn truncate_preview(s: &str, max_chars: usize) -> String {
    let mut out = String::new();
    for (i, ch) in s.chars().enumerate() {
        if i >= max_chars {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}
