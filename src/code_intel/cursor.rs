use crate::code_intel::lexer::{LexToken, TokenKind};

/// Filtering cursor over [`LexToken`] streams that skips non-doc comments (and optionally newlines).
pub struct TokenCursor<'a> {
    tokens: &'a [LexToken],
    idx: usize,
    skip_newlines: bool,
}

impl<'a> TokenCursor<'a> {
    pub fn new(tokens: &'a [LexToken], skip_newlines: bool) -> Self {
        let mut cursor = Self { tokens, idx: 0, skip_newlines };
        cursor.advance_to_significant();
        cursor
    }

    pub fn index(&self) -> usize {
        self.idx
    }

    pub fn set_index(&mut self, idx: usize) {
        self.idx = idx.min(self.tokens.len());
        self.advance_to_significant();
    }

    pub fn raw_tokens(&self) -> &'a [LexToken] {
        self.tokens
    }

    fn is_ignored(&self, kind: TokenKind) -> bool {
        kind == TokenKind::Comment || (self.skip_newlines && kind == TokenKind::Newline)
    }

    fn advance_to_significant(&mut self) {
        while self.tokens.get(self.idx).is_some_and(|t| self.is_ignored(t.kind)) {
            self.idx += 1;
        }
    }

    pub fn is_eof(&self) -> bool {
        self.idx >= self.tokens.len()
    }

    pub fn peek(&self) -> Option<&'a LexToken> {
        self.tokens.get(self.idx)
    }

    pub fn peek_n(&self, offset: usize) -> Option<&'a LexToken> {
        let mut i = self.idx;
        let mut rem = offset;
        while let Some(tok) = self.tokens.get(i) {
            if self.is_ignored(tok.kind) {
                i += 1;
                continue;
            }
            if rem == 0 {
                return Some(tok);
            }
            rem -= 1;
            i += 1;
        }
        None
    }

    pub fn next_token(&mut self) -> Option<&'a LexToken> {
        let tok = self.tokens.get(self.idx)?;
        self.idx += 1;
        self.advance_to_significant();
        Some(tok)
    }

    pub fn eat_kind(&mut self, kind: TokenKind) -> Option<&'a LexToken> {
        self.peek().is_some_and(|t| t.kind == kind).then(|| self.next_token()).flatten()
    }

    pub fn eat_ident(&mut self, expected: &str) -> Option<&'a LexToken> {
        self.peek().is_some_and(|t| t.is_ident(expected)).then(|| self.next_token()).flatten()
    }

    pub fn eat_ident_ci(&mut self, expected: &str) -> Option<&'a LexToken> {
        self.peek()
            .is_some_and(|t| t.is_ident_ci(expected))
            .then(|| self.next_token())
            .flatten()
    }

    /// Consumes a balanced delimiter group such as `{ ... }`, `( ... )`, or `[ ... ]`.
    pub fn skip_balanced(&mut self, open: TokenKind, close: TokenKind) -> Option<&'a LexToken> {
        self.eat_kind(open)?;
        let mut depth = 1usize;
        let mut last = None;
        while let Some(tok) = self.next_token() {
            last = Some(tok);
            if tok.kind == open {
                depth += 1;
            } else if tok.kind == close {
                depth -= 1;
                if depth == 0 {
                    return Some(tok);
                }
            }
        }
        last
    }

    /// Skips generic angle-bracket parameters `<T, U: Clone>` safely without running away on `<` comparisons.
    pub fn skip_angle_generics(&mut self) -> bool {
        let saved = self.idx;
        if self.eat_kind(TokenKind::LAngle).is_none() {
            return false;
        }
        let mut depth = 1usize;
        while let Some(tok) = self.next_token() {
            match tok.kind {
                TokenKind::LAngle => depth += 1,
                TokenKind::RAngle => {
                    depth -= 1;
                    if depth == 0 {
                        return true;
                    }
                }
                TokenKind::Semicolon | TokenKind::LBrace | TokenKind::RBrace => {
                    self.idx = saved;
                    return false;
                }
                _ => {}
            }
        }
        self.idx = saved;
        false
    }

    /// Looks ahead without advancing to find the byte offset after the matching `}` for the next `{`.
    pub fn find_matching_brace_end(&self) -> Option<usize> {
        let mut i = self.idx;
        let mut depth = 0usize;
        while let Some(tok) = self.tokens.get(i) {
            if tok.kind == TokenKind::LBrace {
                depth += 1;
            } else if tok.kind == TokenKind::RBrace {
                depth = depth.saturating_sub(1);
                if depth == 0 {
                    return Some(tok.end_byte);
                }
            }
            i += 1;
        }
        None
    }
}

/// Normalizes multi-line signature slices into compact single-line signatures.
pub fn normalize_signature(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('{').trim_end_matches(';').trim();
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_space = false;
    for ch in trimmed.chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

/// Strips comment prefixes (`///`, `//!`, `/**`, `*/`, `#`) and extracts the first summary paragraph.
pub fn clean_doc_summary(lines: &[String]) -> Option<String> {
    let mut paragraphs = Vec::new();
    for raw in lines {
        let mut s = raw.trim();
        for prefix in ["///", "//!", "/**", "/*!", "//", "#"] {
            if let Some(rest) = s.strip_prefix(prefix) {
                s = rest.trim();
                break;
            }
        }
        s = s.trim_end_matches("*/").trim();
        if s.starts_with("```") {
            break;
        }
        for line in s.lines() {
            let cleaned = line.trim().trim_start_matches('*').trim();
            if cleaned.is_empty() {
                if !paragraphs.is_empty() {
                    return Some(paragraphs.join(" "));
                }
            } else {
                paragraphs.push(cleaned.to_string());
            }
        }
    }
    (!paragraphs.is_empty()).then(|| paragraphs.join(" "))
}
