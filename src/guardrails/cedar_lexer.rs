use std::fmt;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::cedar_ast::{PatternAtom, WildcardPattern};

/// Byte offset range `[start, end)` within a Cedar policy source document.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct SourceSpan {
    pub start: usize,
    pub end: usize,
    pub line: usize,
    pub column: usize,
}

impl SourceSpan {
    pub const fn new(start: usize, end: usize, line: usize, column: usize) -> Self {
        Self {
            start,
            end,
            line,
            column,
        }
    }

    pub fn merge(self, other: Self) -> Self {
        Self {
            start: self.start.min(other.start),
            end: self.end.max(other.end),
            line: self.line,
            column: self.column,
        }
    }
}

/// Structured syntax or lexical error with source caret rendering.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[error("policy parse error at line {}, col {}: {}", span.line, span.column, message)]
pub struct PolicyParseError {
    pub message: String,
    pub span: SourceSpan,
    pub snippet: Option<String>,
}

impl PolicyParseError {
    pub fn new(source: &str, span: SourceSpan, message: impl Into<String>) -> Self {
        let snippet = render_source_caret(source, span);
        Self {
            message: message.into(),
            span,
            snippet,
        }
    }

    pub fn format_diagnostic(&self) -> String {
        match &self.snippet {
            Some(s) => format!("{self}\n{s}"),
            None => self.to_string(),
        }
    }
}

/// Lexical token categories for the Cedar-inspired policy DSL.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TokenKind {
    Permit,
    Forbid,
    When,
    Unless,
    In,
    Is,
    Has,
    Like,
    If,
    Then,
    Else,
    True,
    False,
    Principal,
    Action,
    Resource,
    Context,
    SlotPrincipal,
    SlotResource,
    Ident(String),
    IntLiteral(i64),
    /// String literal carrying both its decoded UTF-8 text and its raw char stream for `like` wildcards.
    StringLiteral {
        decoded: String,
        raw_inner: String,
    },
    At,
    DoubleColon,
    Dot,
    Comma,
    Semicolon,
    Colon,
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    EqEq,
    NotEq,
    Less,
    LessEq,
    Greater,
    GreaterEq,
    AndAnd,
    OrOr,
    Bang,
    Plus,
    Minus,
    Star,
    Eof,
}

impl fmt::Display for TokenKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permit => write!(f, "`permit`"),
            Self::Forbid => write!(f, "`forbid`"),
            Self::When => write!(f, "`when`"),
            Self::Unless => write!(f, "`unless`"),
            Self::In => write!(f, "`in`"),
            Self::Is => write!(f, "`is`"),
            Self::Has => write!(f, "`has`"),
            Self::Like => write!(f, "`like`"),
            Self::If => write!(f, "`if`"),
            Self::Then => write!(f, "`then`"),
            Self::Else => write!(f, "`else`"),
            Self::True => write!(f, "`true`"),
            Self::False => write!(f, "`false`"),
            Self::Principal => write!(f, "`principal`"),
            Self::Action => write!(f, "`action`"),
            Self::Resource => write!(f, "`resource`"),
            Self::Context => write!(f, "`context`"),
            Self::SlotPrincipal => write!(f, "`?principal`"),
            Self::SlotResource => write!(f, "`?resource`"),
            Self::Ident(name) => write!(f, "identifier `{name}`"),
            Self::IntLiteral(n) => write!(f, "integer `{n}`"),
            Self::StringLiteral { decoded, .. } => write!(f, "string \"{decoded}\""),
            Self::At => write!(f, "`@`"),
            Self::DoubleColon => write!(f, "`::`"),
            Self::Dot => write!(f, "`.`"),
            Self::Comma => write!(f, "`,`"),
            Self::Semicolon => write!(f, "`;`"),
            Self::Colon => write!(f, "`:`"),
            Self::LParen => write!(f, "`(`"),
            Self::RParen => write!(f, "`)`"),
            Self::LBracket => write!(f, "`[`"),
            Self::RBracket => write!(f, "`]`"),
            Self::LBrace => write!(f, "`{{`"),
            Self::RBrace => write!(f, "`}}`"),
            Self::EqEq => write!(f, "`==`"),
            Self::NotEq => write!(f, "`!=`"),
            Self::Less => write!(f, "`<`"),
            Self::LessEq => write!(f, "`<=`"),
            Self::Greater => write!(f, "`>`"),
            Self::GreaterEq => write!(f, "`>=`"),
            Self::AndAnd => write!(f, "`&&`"),
            Self::OrOr => write!(f, "`||`"),
            Self::Bang => write!(f, "`!`"),
            Self::Plus => write!(f, "`+`"),
            Self::Minus => write!(f, "`-`"),
            Self::Star => write!(f, "`*`"),
            Self::Eof => write!(f, "end of input"),
        }
    }
}

/// Token paired with its source location.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Token {
    pub kind: TokenKind,
    pub span: SourceSpan,
}

/// Hand-crafted scanner for Cedar-inspired policy files.
pub struct CedarLexer<'a> {
    source: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    col: usize,
}

impl<'a> CedarLexer<'a> {
    pub fn new(source: &'a str) -> Self {
        Self {
            source,
            bytes: source.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    pub fn tokenize_all(source: &'a str) -> Result<Vec<Token>, PolicyParseError> {
        let mut lexer = Self::new(source);
        let mut tokens = Vec::new();
        loop {
            let tok = lexer.next_token()?;
            let is_eof = tok.kind == TokenKind::Eof;
            tokens.push(tok);
            if is_eof {
                break;
            }
        }
        Ok(tokens)
    }

    fn peek_char(&self) -> Option<char> {
        self.source[self.pos..].chars().next()
    }

    fn peek_second_byte(&self) -> Option<u8> {
        self.bytes.get(self.pos + 1).copied()
    }

    fn advance_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.pos += ch.len_utf8();
        if ch == '\n' {
            self.line += 1;
            self.col = 1;
        } else {
            self.col += 1;
        }
        Some(ch)
    }

    fn skip_whitespace_and_comments(&mut self) -> Result<(), PolicyParseError> {
        loop {
            while let Some(ch) = self.peek_char() {
                if ch.is_whitespace() {
                    self.advance_char();
                } else {
                    break;
                }
            }
            if self.pos + 1 < self.bytes.len() && self.bytes[self.pos] == b'/' {
                if self.bytes[self.pos + 1] == b'/' {
                    while let Some(ch) = self.advance_char() {
                        if ch == '\n' {
                            break;
                        }
                    }
                    continue;
                }
                if self.bytes[self.pos + 1] == b'*' {
                    let start_pos = self.pos;
                    let start_line = self.line;
                    let start_col = self.col;
                    self.advance_char();
                    self.advance_char();
                    let mut closed = false;
                    while let Some(ch) = self.advance_char() {
                        if ch == '*' && self.peek_char() == Some('/') {
                            self.advance_char();
                            closed = true;
                            break;
                        }
                    }
                    if !closed {
                        return Err(PolicyParseError::new(
                            self.source,
                            SourceSpan::new(start_pos, self.pos, start_line, start_col),
                            "unterminated block comment `/* ... */`",
                        ));
                    }
                    continue;
                }
            }
            break;
        }
        Ok(())
    }

    pub fn next_token(&mut self) -> Result<Token, PolicyParseError> {
        self.skip_whitespace_and_comments()?;

        let start = self.pos;
        let line = self.line;
        let col = self.col;

        let Some(ch) = self.peek_char() else {
            return Ok(Token {
                kind: TokenKind::Eof,
                span: SourceSpan::new(start, start, line, col),
            });
        };

        if ch == '?' {
            self.advance_char();
            let ident = self.consume_ident_str();
            let span = SourceSpan::new(start, self.pos, line, col);
            return match ident.as_str() {
                "principal" => Ok(Token {
                    kind: TokenKind::SlotPrincipal,
                    span,
                }),
                "resource" => Ok(Token {
                    kind: TokenKind::SlotResource,
                    span,
                }),
                other => Err(PolicyParseError::new(
                    self.source,
                    span,
                    format!(
                        "unsupported template slot `?{other}`: only `?principal` and `?resource` are valid"
                    ),
                )),
            };
        }

        if ch == '"' {
            return self.lex_string(start, line, col);
        }

        if ch.is_ascii_digit() {
            return self.lex_number(start, line, col);
        }

        if ch.is_ascii_alphabetic() || ch == '_' {
            let ident = self.consume_ident_str();
            let span = SourceSpan::new(start, self.pos, line, col);
            let kind = match ident.as_str() {
                "permit" => TokenKind::Permit,
                "forbid" => TokenKind::Forbid,
                "when" => TokenKind::When,
                "unless" => TokenKind::Unless,
                "in" => TokenKind::In,
                "is" => TokenKind::Is,
                "has" => TokenKind::Has,
                "like" => TokenKind::Like,
                "if" => TokenKind::If,
                "then" => TokenKind::Then,
                "else" => TokenKind::Else,
                "true" => TokenKind::True,
                "false" => TokenKind::False,
                "principal" => TokenKind::Principal,
                "action" => TokenKind::Action,
                "resource" => TokenKind::Resource,
                "context" => TokenKind::Context,
                _ => TokenKind::Ident(ident),
            };
            return Ok(Token { kind, span });
        }

        self.advance_char();
        let kind = match ch {
            '@' => TokenKind::At,
            '.' => TokenKind::Dot,
            ',' => TokenKind::Comma,
            ';' => TokenKind::Semicolon,
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            '[' => TokenKind::LBracket,
            ']' => TokenKind::RBracket,
            '{' => TokenKind::LBrace,
            '}' => TokenKind::RBrace,
            '+' => TokenKind::Plus,
            '-' => TokenKind::Minus,
            '*' => TokenKind::Star,
            ':' => {
                if self.peek_char() == Some(':') {
                    self.advance_char();
                    TokenKind::DoubleColon
                } else {
                    TokenKind::Colon
                }
            }
            '=' => {
                if self.peek_char() == Some('=') {
                    self.advance_char();
                    TokenKind::EqEq
                } else {
                    return Err(PolicyParseError::new(
                        self.source,
                        SourceSpan::new(start, self.pos, line, col),
                        "expected `==` for equality comparison (single `=` is not valid)",
                    ));
                }
            }
            '!' => {
                if self.peek_char() == Some('=') {
                    self.advance_char();
                    TokenKind::NotEq
                } else {
                    TokenKind::Bang
                }
            }
            '<' => {
                if self.peek_char() == Some('=') {
                    self.advance_char();
                    TokenKind::LessEq
                } else {
                    TokenKind::Less
                }
            }
            '>' => {
                if self.peek_char() == Some('=') {
                    self.advance_char();
                    TokenKind::GreaterEq
                } else {
                    TokenKind::Greater
                }
            }
            '&' => {
                if self.peek_char() == Some('&') {
                    self.advance_char();
                    TokenKind::AndAnd
                } else {
                    return Err(PolicyParseError::new(
                        self.source,
                        SourceSpan::new(start, self.pos, line, col),
                        "expected `&&` logical AND operator",
                    ));
                }
            }
            '|' => {
                if self.peek_char() == Some('|') {
                    self.advance_char();
                    TokenKind::OrOr
                } else {
                    return Err(PolicyParseError::new(
                        self.source,
                        SourceSpan::new(start, self.pos, line, col),
                        "expected `||` logical OR operator",
                    ));
                }
            }
            other => {
                let _ = self.peek_second_byte();
                return Err(PolicyParseError::new(
                    self.source,
                    SourceSpan::new(start, self.pos, line, col),
                    format!("unexpected character `{other}`"),
                ));
            }
        };

        Ok(Token {
            kind,
            span: SourceSpan::new(start, self.pos, line, col),
        })
    }

    fn consume_ident_str(&mut self) -> String {
        let begin = self.pos;
        while let Some(ch) = self.peek_char() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                self.advance_char();
            } else {
                break;
            }
        }
        self.source[begin..self.pos].to_string()
    }

    fn lex_number(
        &mut self,
        start: usize,
        line: usize,
        col: usize,
    ) -> Result<Token, PolicyParseError> {
        while let Some(ch) = self.peek_char() {
            if ch.is_ascii_digit() || ch == '_' {
                self.advance_char();
            } else {
                break;
            }
        }
        let raw = &self.source[start..self.pos];
        let cleaned: String = raw.chars().filter(|c| *c != '_').collect();
        let span = SourceSpan::new(start, self.pos, line, col);
        let value: i64 = cleaned.parse().map_err(|_| {
            PolicyParseError::new(
                self.source,
                span,
                format!("integer literal `{raw}` overflows 64-bit signed integer"),
            )
        })?;
        Ok(Token {
            kind: TokenKind::IntLiteral(value),
            span,
        })
    }

    fn lex_string(
        &mut self,
        start: usize,
        line: usize,
        col: usize,
    ) -> Result<Token, PolicyParseError> {
        self.advance_char(); // opening `"`
        let inner_start = self.pos;
        let mut decoded = String::new();
        while let Some(ch) = self.advance_char() {
            if ch == '"' {
                let inner_end = self.pos - 1;
                let raw_inner = self.source[inner_start..inner_end].to_string();
                return Ok(Token {
                    kind: TokenKind::StringLiteral { decoded, raw_inner },
                    span: SourceSpan::new(start, self.pos, line, col),
                });
            }
            if ch == '\\' {
                let Some(esc) = self.advance_char() else {
                    break;
                };
                match esc {
                    'n' => decoded.push('\n'),
                    'r' => decoded.push('\r'),
                    't' => decoded.push('\t'),
                    '\\' => decoded.push('\\'),
                    '"' => decoded.push('"'),
                    '\'' => decoded.push('\''),
                    '0' => decoded.push('\0'),
                    '*' => decoded.push('*'),
                    'u' => {
                        let code = self.consume_unicode_escape(start, line, col)?;
                        decoded.push(code);
                    }
                    other => {
                        return Err(PolicyParseError::new(
                            self.source,
                            SourceSpan::new(start, self.pos, line, col),
                            format!("invalid string escape sequence `\\{other}`"),
                        ));
                    }
                }
            } else {
                decoded.push(ch);
            }
        }
        Err(PolicyParseError::new(
            self.source,
            SourceSpan::new(start, self.pos, line, col),
            "unterminated string literal",
        ))
    }

    fn consume_unicode_escape(
        &mut self,
        start: usize,
        line: usize,
        col: usize,
    ) -> Result<char, PolicyParseError> {
        if self.advance_char() != Some('{') {
            return Err(PolicyParseError::new(
                self.source,
                SourceSpan::new(start, self.pos, line, col),
                "expected `{` after `\\u` escape",
            ));
        }
        let mut hex = String::new();
        while let Some(ch) = self.advance_char() {
            if ch == '}' {
                let cp = u32::from_str_radix(&hex, 16).map_err(|_| {
                    PolicyParseError::new(
                        self.source,
                        SourceSpan::new(start, self.pos, line, col),
                        format!("invalid hex codepoint `\\u{{{hex}}}`"),
                    )
                })?;
                return char::from_u32(cp).ok_or_else(|| {
                    PolicyParseError::new(
                        self.source,
                        SourceSpan::new(start, self.pos, line, col),
                        format!("invalid Unicode scalar value `\\u{{{hex}}}`"),
                    )
                });
            }
            hex.push(ch);
        }
        Err(PolicyParseError::new(
            self.source,
            SourceSpan::new(start, self.pos, line, col),
            "unterminated `\\u{...}` escape",
        ))
    }
}

/// Compiles raw string inner text from a Cedar `like "..."` literal into wildcard atoms (`*` vs `\*`).
pub fn compile_like_pattern(
    source: &str,
    span: SourceSpan,
    raw_inner: &str,
) -> Result<WildcardPattern, PolicyParseError> {
    let mut atoms = Vec::new();
    let mut chars = raw_inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '*' {
            if atoms.last() != Some(&PatternAtom::Wildcard) {
                atoms.push(PatternAtom::Wildcard);
            }
        } else if ch == '\\' {
            let Some(esc) = chars.next() else {
                return Err(PolicyParseError::new(
                    source,
                    span,
                    "trailing backslash in `like` pattern",
                ));
            };
            let resolved = match esc {
                '*' => '*',
                '\\' => '\\',
                '"' => '"',
                '\'' => '\'',
                'n' => '\n',
                'r' => '\r',
                't' => '\t',
                '0' => '\0',
                other => {
                    return Err(PolicyParseError::new(
                        source,
                        span,
                        format!("unsupported escape `\\{other}` in `like` pattern"),
                    ));
                }
            };
            atoms.push(PatternAtom::Char(resolved));
        } else {
            atoms.push(PatternAtom::Char(ch));
        }
    }
    Ok(WildcardPattern::new(raw_inner, atoms))
}

fn render_source_caret(source: &str, span: SourceSpan) -> Option<String> {
    let line_text = source.lines().nth(span.line.saturating_sub(1))?;
    let col_idx = span.column.saturating_sub(1);
    let width = span.end.saturating_sub(span.start).max(1).min(40);
    let pad = " ".repeat(col_idx);
    let carets = "^".repeat(width);
    Some(format!(
        "  --> line {}:{}\n   |\n{:>2} | {}\n   | {}{}",
        span.line, span.column, span.line, line_text, pad, carets
    ))
}
