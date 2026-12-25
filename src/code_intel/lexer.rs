pub use crate::code_intel::cursor::{TokenCursor, clean_doc_summary, normalize_signature};
use crate::code_intel::types::{Language, LineIndex, TextSpan};

/// Language-specific lexical configuration driving [`SourceScanner`].
#[derive(Debug, Clone, Copy)]
pub struct LexProfile {
    pub line_comments: &'static [&'static str],
    pub doc_line_prefixes: &'static [&'static str],
    pub block_comment: Option<(&'static str, &'static str)>,
    pub nested_block_comments: bool,
    pub python_triple_quotes: bool,
    pub rust_raw_strings: bool,
    pub rust_lifetimes: bool,
    pub backtick_strings: bool,
    pub c_char_literals: bool,
    pub hash_directives: bool,
    pub dollar_ident: bool,
    pub sql_quoted_ident: bool,
}

impl LexProfile {
    pub const DEFAULT: Self = Self {
        line_comments: &[],
        doc_line_prefixes: &[],
        block_comment: None,
        nested_block_comments: false,
        python_triple_quotes: false,
        rust_raw_strings: false,
        rust_lifetimes: false,
        backtick_strings: false,
        c_char_literals: false,
        hash_directives: false,
        dollar_ident: false,
        sql_quoted_ident: false,
    };

    pub fn for_language(language: Language) -> Self {
        match language {
            Language::Rust => Self {
                line_comments: &["//"],
                doc_line_prefixes: &["///", "//!"],
                block_comment: Some(("/*", "*/")),
                nested_block_comments: true,
                rust_raw_strings: true,
                rust_lifetimes: true,
                c_char_literals: true,
                ..Self::DEFAULT
            },
            Language::Python => Self {
                line_comments: &["#"],
                python_triple_quotes: true,
                ..Self::DEFAULT
            },
            Language::TypeScript | Language::JavaScript => Self {
                line_comments: &["//"],
                doc_line_prefixes: &["///"],
                block_comment: Some(("/*", "*/")),
                backtick_strings: true,
                dollar_ident: true,
                ..Self::DEFAULT
            },
            Language::Go => Self {
                line_comments: &["//"],
                doc_line_prefixes: &["//"],
                block_comment: Some(("/*", "*/")),
                backtick_strings: true,
                c_char_literals: true,
                ..Self::DEFAULT
            },
            Language::Java => Self {
                line_comments: &["//"],
                block_comment: Some(("/*", "*/")),
                python_triple_quotes: true,
                c_char_literals: true,
                dollar_ident: true,
                ..Self::DEFAULT
            },
            Language::C | Language::Cpp => Self {
                line_comments: &["//"],
                doc_line_prefixes: &["///", "//!"],
                block_comment: Some(("/*", "*/")),
                c_char_literals: true,
                hash_directives: true,
                ..Self::DEFAULT
            },
            Language::Sql => Self {
                line_comments: &["--"],
                block_comment: Some(("/*", "*/")),
                dollar_ident: true,
                sql_quoted_ident: true,
                ..Self::DEFAULT
            },
            Language::Toml => Self {
                line_comments: &["#"],
                python_triple_quotes: true,
                ..Self::DEFAULT
            },
            Language::Markdown | Language::Unknown => Self::DEFAULT,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TokenKind {
    Ident,
    Number,
    StringLit,
    CharLit,
    Lifetime,
    DocComment,
    Comment,
    Directive,
    LParen,
    RParen,
    LBrace,
    RBrace,
    LBracket,
    RBracket,
    LAngle,
    RAngle,
    Semicolon,
    Colon,
    DoubleColon,
    Comma,
    Dot,
    Ellipsis,
    Arrow,
    FatArrow,
    At,
    Hash,
    Question,
    Assign,
    Star,
    Amp,
    Pipe,
    Bang,
    Tilde,
    Operator,
    Newline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LexToken {
    pub kind: TokenKind,
    pub text: String,
    pub start_byte: usize,
    pub end_byte: usize,
    pub line: usize,
    pub col: usize,
    pub at_line_start: bool,
    pub line_indent: usize,
}

impl LexToken {
    pub fn span(&self, index: &LineIndex, source: &str) -> TextSpan {
        index.span(self.start_byte, self.end_byte, source)
    }

    pub fn is_ident(&self, expected: &str) -> bool {
        self.kind == TokenKind::Ident && self.text == expected
    }

    pub fn is_ident_ci(&self, expected: &str) -> bool {
        self.kind == TokenKind::Ident && self.text.eq_ignore_ascii_case(expected)
    }
}

/// Pure-Rust UTF-8 lexical scanner producing structural tokens across all supported languages.
pub struct SourceScanner<'a> {
    source: &'a str,
    bytes: &'a [u8],
    profile: LexProfile,
    pos: usize,
    line: usize,
    col: usize,
    at_line_start: bool,
    current_indent: usize,
}

impl<'a> SourceScanner<'a> {
    pub fn new(source: &'a str, language: Language) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            profile: LexProfile::for_language(language),
            pos: 0,
            line: 1,
            col: 1,
            at_line_start: true,
            current_indent: 0,
        }
    }

    pub fn tokenize_all(source: &'a str, language: Language) -> Vec<LexToken> {
        let mut scanner = Self::new(source, language);
        let mut tokens = Vec::with_capacity(source.len() / 5 + 8);
        while let Some(tok) = scanner.next_raw_token() {
            tokens.push(tok);
        }
        tokens
    }

    fn peek_byte(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn remaining(&self) -> &'a str {
        &self.source[self.pos..]
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.remaining().chars().next()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.col = 1;
            self.at_line_start = true;
            self.current_indent = 0;
        } else {
            self.col += 1;
        }
        Some(ch)
    }

    fn advance_bytes(&mut self, count: usize) {
        let target = (self.pos + count).min(self.bytes.len());
        while self.pos < target && self.advance_char().is_some() {}
    }

    fn skip_horizontal_whitespace(&mut self) {
        while let Some(b) = self.peek_byte(0) {
            match b {
                b' ' => {
                    if self.at_line_start {
                        self.current_indent += 1;
                    }
                    self.pos += 1;
                    self.col += 1;
                }
                b'\t' => {
                    if self.at_line_start {
                        self.current_indent += 4;
                    }
                    self.pos += 1;
                    self.col += 1;
                }
                b'\r' => self.pos += 1,
                _ => break,
            }
        }
    }

    fn make_tok(
        &self,
        kind: TokenKind,
        text: String,
        start_byte: usize,
        meta: (usize, usize, bool, usize),
    ) -> LexToken {
        LexToken {
            kind,
            text,
            start_byte,
            end_byte: self.pos,
            line: meta.0,
            col: meta.1,
            at_line_start: meta.2,
            line_indent: meta.3,
        }
    }

    fn slice_tok(&self, kind: TokenKind, start_byte: usize, meta: (usize, usize, bool, usize)) -> LexToken {
        self.make_tok(kind, self.source[start_byte..self.pos].to_string(), start_byte, meta)
    }

    fn next_raw_token(&mut self) -> Option<LexToken> {
        self.skip_horizontal_whitespace();
        if self.pos >= self.bytes.len() {
            return None;
        }

        let start_byte = self.pos;
        let meta = (self.line, self.col, self.at_line_start, self.current_indent);

        if self.peek_byte(0) == Some(b'\n') {
            self.advance_char();
            return Some(self.make_tok(TokenKind::Newline, "\n".to_string(), start_byte, meta));
        }

        self.at_line_start = false;
        let rem = self.remaining();

        if self.profile.hash_directives && meta.2 && rem.starts_with('#') {
            while let Some(b) = self.peek_byte(0) {
                if b == b'\n' {
                    break;
                }
                if b == b'\\' && self.peek_byte(1) == Some(b'\n') {
                    self.advance_bytes(2);
                } else if b == b'\\' && self.peek_byte(1) == Some(b'\r') && self.peek_byte(2) == Some(b'\n') {
                    self.advance_bytes(3);
                } else {
                    self.advance_char();
                }
            }
            return Some(self.slice_tok(TokenKind::Directive, start_byte, meta));
        }

        if let Some((open, close)) = self.profile.block_comment
            && rem.starts_with(open)
        {
            let is_doc = (rem.starts_with("/**") && !rem.starts_with("/***")) || rem.starts_with("/*!");
            self.advance_bytes(open.len());
            let mut depth = 1usize;
            while self.pos < self.bytes.len() && depth > 0 {
                let cur = self.remaining();
                if self.profile.nested_block_comments && cur.starts_with(open) {
                    depth += 1;
                    self.advance_bytes(open.len());
                } else if cur.starts_with(close) {
                    depth -= 1;
                    self.advance_bytes(close.len());
                } else {
                    self.advance_char();
                }
            }
            let kind = if is_doc { TokenKind::DocComment } else { TokenKind::Comment };
            return Some(self.slice_tok(kind, start_byte, meta));
        }

        for lc in self.profile.line_comments {
            if rem.starts_with(lc) {
                let is_doc = self
                    .profile
                    .doc_line_prefixes
                    .iter()
                    .any(|p| rem.starts_with(p) && !rem.starts_with("////"));
                while self.peek_byte(0).is_some_and(|b| b != b'\n') {
                    self.advance_char();
                }
                let kind = if is_doc { TokenKind::DocComment } else { TokenKind::Comment };
                return Some(self.slice_tok(kind, start_byte, meta));
            }
        }

        if self.profile.rust_raw_strings {
            if rem.starts_with("r#")
                && rem.as_bytes().get(2).is_some_and(|b| b.is_ascii_alphabetic() || *b == b'_')
            {
                self.advance_bytes(2);
                self.consume_ident_tail();
                let raw_name = self.source[start_byte + 2..self.pos].to_string();
                return Some(self.make_tok(TokenKind::Ident, raw_name, start_byte, meta));
            }
            if let Some((hashes, open_len)) = detect_rust_raw_string_prefix(rem) {
                self.advance_bytes(open_len);
                while self.pos < self.bytes.len() {
                    if self.peek_byte(0) == Some(b'"') {
                        self.advance_char();
                        if (0..hashes).all(|i| self.peek_byte(i) == Some(b'#')) {
                            self.advance_bytes(hashes);
                            break;
                        }
                    } else {
                        self.advance_char();
                    }
                }
                return Some(self.slice_tok(TokenKind::StringLit, start_byte, meta));
            }
        }

        if self.profile.python_triple_quotes {
            if let Some(py_prefix) = detect_python_string_prefix(rem) {
                self.advance_bytes(py_prefix);
                return Some(self.scan_quoted_string(start_byte, meta));
            }
            if rem.starts_with("\"\"\"") || rem.starts_with("'''") {
                return Some(self.scan_quoted_string(start_byte, meta));
            }
        }

        if self.profile.sql_quoted_ident && (rem.starts_with('"') || rem.starts_with('`')) {
            let quote = self.advance_char().unwrap_or('"');
            let inner_start = self.pos;
            while let Some(ch) = self.remaining().chars().next() {
                if ch == quote {
                    if self.remaining()[ch.len_utf8()..].starts_with(quote) {
                        self.advance_bytes(2 * ch.len_utf8());
                        continue;
                    }
                    break;
                }
                self.advance_char();
            }
            let inner = self.source[inner_start..self.pos].to_string();
            if self.remaining().starts_with(quote) {
                self.advance_char();
            }
            return Some(self.make_tok(TokenKind::Ident, inner, start_byte, meta));
        }

        if self.profile.backtick_strings && rem.starts_with('`') {
            self.advance_char();
            let allow_escape = !matches!(self.profile.doc_line_prefixes, ["//"]);
            while let Some(ch) = self.advance_char() {
                if ch == '\\' && allow_escape {
                    let _ = self.advance_char();
                } else if ch == '`' {
                    break;
                }
            }
            return Some(self.slice_tok(TokenKind::StringLit, start_byte, meta));
        }

        if rem.starts_with('"') {
            self.advance_char();
            while let Some(ch) = self.advance_char() {
                if ch == '\\' {
                    let _ = self.advance_char();
                } else if ch == '"' {
                    break;
                }
            }
            return Some(self.slice_tok(TokenKind::StringLit, start_byte, meta));
        }

        if rem.starts_with('\'') {
            if self.profile.rust_lifetimes && is_rust_lifetime(rem) {
                self.advance_char();
                self.consume_ident_tail();
                return Some(self.slice_tok(TokenKind::Lifetime, start_byte, meta));
            }
            self.advance_char();
            while let Some(ch) = self.advance_char() {
                if ch == '\\' && !self.profile.sql_quoted_ident {
                    let _ = self.advance_char();
                } else if ch == '\'' {
                    if self.profile.sql_quoted_ident && self.peek_byte(0) == Some(b'\'') {
                        self.advance_char();
                        continue;
                    }
                    break;
                } else if ch == '\n' && self.profile.c_char_literals {
                    break;
                }
            }
            let kind = if self.profile.c_char_literals { TokenKind::CharLit } else { TokenKind::StringLit };
            return Some(self.slice_tok(kind, start_byte, meta));
        }

        let first_ch = rem.chars().next()?;
        if first_ch.is_ascii_digit() {
            self.advance_char();
            while let Some(ch) = self.remaining().chars().next() {
                if (ch.is_ascii_alphanumeric() || ch == '_' || ch == '.')
                    && !(ch == '.' && self.remaining().starts_with(".."))
                {
                    self.advance_char();
                } else {
                    break;
                }
            }
            return Some(self.slice_tok(TokenKind::Number, start_byte, meta));
        }

        if is_ident_start(first_ch, self.profile.dollar_ident) {
            self.advance_char();
            self.consume_ident_tail();
            return Some(self.slice_tok(TokenKind::Ident, start_byte, meta));
        }

        for (pat, kind) in [
            ("...", TokenKind::Ellipsis),
            ("::", TokenKind::DoubleColon),
            ("->", TokenKind::Arrow),
            ("=>", TokenKind::FatArrow),
            ("==", TokenKind::Operator),
            ("!=", TokenKind::Operator),
            ("<=", TokenKind::Operator),
            (">=", TokenKind::Operator),
            ("&&", TokenKind::Operator),
            ("||", TokenKind::Operator),
            ("+=", TokenKind::Operator),
            ("-=", TokenKind::Operator),
            ("*=", TokenKind::Operator),
            ("/=", TokenKind::Operator),
            (":=", TokenKind::Operator),
            ("<<", TokenKind::Operator),
        ] {
            if rem.starts_with(pat) {
                self.advance_bytes(pat.len());
                return Some(self.slice_tok(kind, start_byte, meta));
            }
        }

        self.advance_char();
        let kind = match first_ch {
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            '{' => TokenKind::LBrace,
            '}' => TokenKind::RBrace,
            '[' => TokenKind::LBracket,
            ']' => TokenKind::RBracket,
            '<' => TokenKind::LAngle,
            '>' => TokenKind::RAngle,
            ';' => TokenKind::Semicolon,
            ':' => TokenKind::Colon,
            ',' => TokenKind::Comma,
            '.' => TokenKind::Dot,
            '@' => TokenKind::At,
            '#' => TokenKind::Hash,
            '?' => TokenKind::Question,
            '=' => TokenKind::Assign,
            '*' => TokenKind::Star,
            '&' => TokenKind::Amp,
            '|' => TokenKind::Pipe,
            '!' => TokenKind::Bang,
            '~' => TokenKind::Tilde,
            _ => TokenKind::Operator,
        };
        Some(self.slice_tok(kind, start_byte, meta))
    }

    fn scan_quoted_string(&mut self, start_byte: usize, meta: (usize, usize, bool, usize)) -> LexToken {
        let rem = self.remaining();
        if rem.starts_with("\"\"\"") || rem.starts_with("'''") {
            let delim = rem[..3].to_string();
            self.advance_bytes(3);
            while self.pos < self.bytes.len() {
                if self.remaining().starts_with(&delim) {
                    self.advance_bytes(3);
                    break;
                }
                if self.peek_byte(0) == Some(b'\\') {
                    self.advance_char();
                }
                self.advance_char();
            }
        } else if let Some(quote) = self.advance_char() {
            while let Some(ch) = self.advance_char() {
                if ch == '\\' {
                    let _ = self.advance_char();
                } else if ch == quote {
                    break;
                }
            }
        }
        self.slice_tok(TokenKind::StringLit, start_byte, meta)
    }

    fn consume_ident_tail(&mut self) {
        while let Some(ch) = self.remaining().chars().next() {
            if is_ident_continue(ch, self.profile.dollar_ident) {
                self.advance_char();
            } else {
                break;
            }
        }
    }
}

fn detect_rust_raw_string_prefix(rem: &str) -> Option<(usize, usize)> {
    let bytes = rem.as_bytes();
    let mut idx = usize::from(matches!(bytes.first(), Some(b'b' | b'c')));
    if bytes.get(idx) != Some(&b'r') {
        return None;
    }
    idx += 1;
    let mut hashes = 0;
    while bytes.get(idx) == Some(&b'#') {
        hashes += 1;
        idx += 1;
    }
    (bytes.get(idx) == Some(&b'"')).then_some((hashes, idx + 1))
}

fn detect_python_string_prefix(rem: &str) -> Option<usize> {
    let bytes = rem.as_bytes();
    let p0 = *bytes.first()?;
    if !matches!(p0, b'r' | b'R' | b'f' | b'F' | b'b' | b'B' | b'u' | b'U') {
        return None;
    }
    if matches!(bytes.get(1), Some(b'"' | b'\'')) {
        return Some(1);
    }
    if bytes.get(1).is_some_and(|p1| matches!(p1, b'r' | b'R' | b'f' | b'F' | b'b' | b'B'))
        && matches!(bytes.get(2), Some(b'"' | b'\''))
    {
        return Some(2);
    }
    None
}

fn is_rust_lifetime(rem: &str) -> bool {
    let mut chars = rem.chars();
    if chars.next() != Some('\'') {
        return false;
    }
    let Some(second) = chars.next() else {
        return false;
    };
    if second == '_' {
        return chars.next() != Some('\'');
    }
    if !is_ident_start(second, false) {
        return false;
    }
    for ch in chars {
        if ch == '\'' {
            return false;
        }
        if !is_ident_continue(ch, false) {
            return true;
        }
    }
    true
}

pub fn is_ident_start(ch: char, allow_dollar: bool) -> bool {
    ch == '_' || (allow_dollar && ch == '$') || ch.is_alphabetic()
}

pub fn is_ident_continue(ch: char, allow_dollar: bool) -> bool {
    is_ident_start(ch, allow_dollar) || ch.is_numeric()
}
