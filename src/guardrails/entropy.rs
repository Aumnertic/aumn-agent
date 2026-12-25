use serde::{Deserialize, Serialize};

/// Character-set family inferred for a high-entropy candidate token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum CharsetClass {
    HexLowerOrUpper,
    Base64Like,
    Base62Alnum,
    AsciiPrintableSymbol,
    NaturalIdentifier,
}

/// Candidate high-entropy secret span discovered by `EntropyScanner`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HighEntropyHit {
    pub start: usize,
    pub end: usize,
    pub token: String,
    pub shannon_bits_per_char: f64,
    pub charset: CharsetClass,
    pub context_boosted: bool,
}

/// Character-class-aware Shannon entropy calculator and high-entropy credential scanner
/// with false-positive suppressors for UUIDs, Git commit SHAs, file paths, URLs, and code identifiers.
#[derive(Debug, Clone)]
pub struct EntropyScanner {
    pub min_token_len: usize,
    pub max_token_len: usize,
    pub hex_threshold: f64,
    pub base64_threshold: f64,
    pub symbol_threshold: f64,
}

impl Default for EntropyScanner {
    fn default() -> Self {
        Self {
            min_token_len: 20,
            max_token_len: 256,
            hex_threshold: 3.35,
            base64_threshold: 4.35,
            symbol_threshold: 4.50,
        }
    }
}

const SECRET_CONTEXT_KEYWORDS: &[&str] = &[
    "secret",
    "token",
    "apikey",
    "api_key",
    "api-key",
    "password",
    "passwd",
    "pwd",
    "bearer",
    "authorization",
    "private_key",
    "client_secret",
    "signing_key",
    "webhook_secret",
    "access_key",
];

impl EntropyScanner {
    /// Computes exact Shannon entropy `H(X) = -sum p_i log2(p_i)` in bits per character.
    pub fn shannon_entropy(s: &str) -> f64 {
        if s.is_empty() {
            return 0.0;
        }
        let mut counts = [0u32; 256];
        let mut overflow_counts = std::collections::HashMap::<char, u32>::new();
        let mut total = 0usize;

        for ch in s.chars() {
            total += 1;
            let cp = ch as u32;
            if cp < 256 {
                counts[cp as usize] += 1;
            } else {
                *overflow_counts.entry(ch).or_insert(0) += 1;
            }
        }

        let n = total as f64;
        let mut entropy = 0.0_f64;
        for &c in &counts {
            if c > 0 {
                let p = f64::from(c) / n;
                entropy -= p * p.log2();
            }
        }
        for &c in overflow_counts.values() {
            let p = f64::from(c) / n;
            entropy -= p * p.log2();
        }
        entropy
    }

    pub fn classify_charset(token: &str) -> CharsetClass {
        if token.chars().all(|c| c.is_ascii_hexdigit()) {
            return CharsetClass::HexLowerOrUpper;
        }
        let has_upper = token.chars().any(|c| c.is_ascii_uppercase());
        let has_lower = token.chars().any(|c| c.is_ascii_lowercase());
        let has_digit = token.chars().any(|c| c.is_ascii_digit());
        let all_b64 = token
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '/' | '=' | '-' | '_'));

        if !has_digit && (token.contains('_') || (has_upper && has_lower)) {
            return CharsetClass::NaturalIdentifier;
        }
        if token.chars().all(|c| c.is_ascii_alphanumeric()) && has_digit && (has_upper || has_lower)
        {
            return CharsetClass::Base62Alnum;
        }
        if all_b64 && has_digit && (has_upper || has_lower) {
            return CharsetClass::Base64Like;
        }
        CharsetClass::AsciiPrintableSymbol
    }

    /// Scans `text` for high-entropy secret tokens while filtering out benign UUIDs, paths, URLs, and camelCase/snake_case names.
    pub fn scan(&self, text: &str) -> Vec<HighEntropyHit> {
        let mut hits = Vec::new();
        for (start, end, candidate) in extract_candidate_tokens(text) {
            let char_len = candidate.chars().count();
            if char_len < self.min_token_len || char_len > self.max_token_len {
                continue;
            }
            if is_benign_non_secret(candidate) {
                continue;
            }

            let charset = Self::classify_charset(candidate);
            if charset == CharsetClass::NaturalIdentifier {
                continue;
            }

            let context_boosted = has_nearby_secret_keyword(text, start);
            // Pure 32/40/64-char hex strings without secret context keywords are usually Git SHAs or SHA-256 digests
            if charset == CharsetClass::HexLowerOrUpper
                && matches!(char_len, 32 | 40 | 64)
                && !context_boosted
            {
                continue;
            }

            let bits = Self::shannon_entropy(candidate);
            let base_threshold = match charset {
                CharsetClass::HexLowerOrUpper => self.hex_threshold,
                CharsetClass::Base64Like | CharsetClass::Base62Alnum => self.base64_threshold,
                CharsetClass::AsciiPrintableSymbol => self.symbol_threshold,
                CharsetClass::NaturalIdentifier => f64::INFINITY,
            };
            let effective_threshold = if context_boosted {
                base_threshold - 0.35
            } else {
                base_threshold
            };

            if bits >= effective_threshold {
                hits.push(HighEntropyHit {
                    start,
                    end,
                    token: candidate.to_string(),
                    shannon_bits_per_char: bits,
                    charset,
                    context_boosted,
                });
            }
        }
        hits
    }
}

fn extract_candidate_tokens(text: &str) -> Vec<(usize, usize, &str)> {
    let mut out = Vec::new();
    let mut tok_start: Option<usize> = None;

    for (idx, ch) in text.char_indices() {
        let is_tok = ch.is_ascii_alphanumeric()
            || matches!(ch, '+' | '/' | '=' | '_' | '-' | '.' | ':');
        if is_tok {
            if tok_start.is_none() {
                tok_start = Some(idx);
            }
        } else if let Some(s) = tok_start.take() {
            push_trimmed_candidate(text, s, idx, &mut out);
        }
    }
    if let Some(s) = tok_start {
        push_trimmed_candidate(text, s, text.len(), &mut out);
    }
    out
}

fn push_trimmed_candidate<'a>(
    text: &'a str,
    mut start: usize,
    mut end: usize,
    out: &mut Vec<(usize, usize, &'a str)>,
) {
    let bytes = text.as_bytes();
    while start < end && matches!(bytes[start], b'.' | b':' | b'-' | b'=') {
        start += 1;
    }
    while end > start && matches!(bytes[end - 1], b'.' | b':') {
        end -= 1;
    }
    if start < end {
        out.push((start, end, &text[start..end]));
    }
}

fn has_nearby_secret_keyword(text: &str, token_start: usize) -> bool {
    let window_start = token_start.saturating_sub(64);
    let mut safe_start = window_start;
    while safe_start < token_start && !text.is_char_boundary(safe_start) {
        safe_start += 1;
    }
    let prefix = text[safe_start..token_start].to_ascii_lowercase();
    SECRET_CONTEXT_KEYWORDS.iter().any(|kw| prefix.contains(kw))
}

fn is_benign_non_secret(candidate: &str) -> bool {
    // 1. Standard 36-char UUID `8-4-4-4-12`
    if candidate.len() == 36 {
        let parts: Vec<&str> = candidate.split('-').collect();
        if parts.len() == 5
            && parts[0].len() == 8
            && parts[1].len() == 4
            && parts[2].len() == 4
            && parts[3].len() == 4
            && parts[4].len() == 12
            && parts.iter().all(|p| p.chars().all(|c| c.is_ascii_hexdigit()))
        {
            return true;
        }
    }
    // 2. URLs, filesystem paths, Rust/Java qualified paths, or AWS example placeholder fixtures
    if candidate.starts_with("http://")
        || candidate.starts_with("https://")
        || candidate.contains("::")
        || candidate.matches('/').count() >= 2 && !candidate.ends_with('=')
        || candidate.matches('.').count() >= 3
        || candidate.contains("EXAMPLE")
    {
        return true;
    }
    // 3. No digits at all and contains camelCase / snake_case / kebab-case word structure
    let digit_count = candidate.chars().filter(|c| c.is_ascii_digit()).count();
    if digit_count == 0 {
        return true;
    }
    false
}
