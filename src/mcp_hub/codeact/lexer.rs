//! Zero-Unsafe Deterministic UTF-8 Lexer for the CodeAct Pipeline DSL.

use crate::mcp_hub::codeact::ast::SourceSpan;

#[derive(Debug, Clone, PartialEq)]
pub enum TokenKind {
    // Keywords
    Let,
    Mut,
    If,
    Else,
    For,
    In,
    Parallel,
    Return,
    Try,
    Catch,
    Assert,
    Tool,
    True,
    False,
    Null,

    // Literals & identifiers
    Ident(String),
    Int(i64),
    Float(f64),
    Str(String),
    /// Inline JSONPath projection suffix such as `$.items[*].id` or `$..title`.
    JsonPath(String),

    // Operators & delimiters
    PipeGt,       // |>
    QuestionDot,  // ?.
    DoubleQuest,  // ??
    ColonColon,   // ::
    FatArrow,     // =>
    DotDot,       // ..
    EqEq,         // ==
    BangEq,       // !=
    LtEq,         // <=
    GtEq,         // >=
    AndAnd,       // &&
    OrOr,         // ||
    LParen,
    RParen,
    LBracket,
    RBracket,
    LBrace,
    RBrace,
    Comma,
    Colon,
    Semi,
    Dot,
    Bar,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Bang,
    Eq,
    Lt,
    Gt,
    Eof,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SpannedToken {
    pub kind: TokenKind,
    pub span: SourceSpan,
}

/// Tokenizes a CodeAct script into a flat stream ending with `TokenKind::Eof`.
pub fn tokenize_codeact(source: &str) -> Result<Vec<SpannedToken>, (SourceSpan, String)> {
    let mut lexer = LexerState::new(source);
    lexer.lex_all()
}

struct LexerState<'a> {
    src: &'a str,
    bytes: &'a [u8],
    pos: usize,
    line: usize,
    col: usize,
}

impl<'a> LexerState<'a> {
    fn new(src: &'a str) -> Self {
        Self {
            src,
            bytes: src.as_bytes(),
            pos: 0,
            line: 1,
            col: 1,
        }
    }

    fn lex_all(&mut self) -> Result<Vec<SpannedToken>, (SourceSpan, String)> {
        let mut tokens = Vec::new();
        loop {
            self.skip_whitespace_and_comments()?;
            let start_pos = self.pos;
            let start_line = self.line;
            let start_col = self.col;

            let Some(ch) = self.peek_char() else {
                tokens.push(SpannedToken {
                    kind: TokenKind::Eof,
                    span: SourceSpan::new(start_pos, start_pos, start_line, start_col),
                });
                break;
            };

            if ch == '"' || ch == '\'' {
                let s = self.read_string_literal(ch)?;
                let span = SourceSpan::new(start_pos, self.pos, start_line, start_col);
                tokens.push(SpannedToken {
                    kind: TokenKind::Str(s),
                    span,
                });
                continue;
            }

            if ch == '$' {
                let jp = self.read_jsonpath_literal()?;
                let span = SourceSpan::new(start_pos, self.pos, start_line, start_col);
                tokens.push(SpannedToken {
                    kind: TokenKind::JsonPath(jp),
                    span,
                });
                continue;
            }

            if ch.is_ascii_digit() {
                let kind = self.read_number_literal()?;
                let span = SourceSpan::new(start_pos, self.pos, start_line, start_col);
                tokens.push(SpannedToken { kind, span });
                continue;
            }

            if is_ident_start(ch) {
                let ident = self.read_identifier();
                let kind = match ident.as_str() {
                    "let" => TokenKind::Let,
                    "mut" => TokenKind::Mut,
                    "if" => TokenKind::If,
                    "else" => TokenKind::Else,
                    "for" => TokenKind::For,
                    "in" => TokenKind::In,
                    "parallel" => TokenKind::Parallel,
                    "return" => TokenKind::Return,
                    "try" => TokenKind::Try,
                    "catch" => TokenKind::Catch,
                    "assert" => TokenKind::Assert,
                    "tool" => TokenKind::Tool,
                    "true" => TokenKind::True,
                    "false" => TokenKind::False,
                    "null" => TokenKind::Null,
                    _ => TokenKind::Ident(ident),
                };
                let span = SourceSpan::new(start_pos, self.pos, start_line, start_col);
                tokens.push(SpannedToken { kind, span });
                continue;
            }

            let kind = self.read_operator_or_punct(start_pos, start_line, start_col)?;
            let span = SourceSpan::new(start_pos, self.pos, start_line, start_col);
            tokens.push(SpannedToken { kind, span });
        }
        Ok(tokens)
    }

    fn skip_whitespace_and_comments(&mut self) -> Result<(), (SourceSpan, String)> {
        loop {
            while let Some(ch) = self.peek_char() {
                if ch.is_whitespace() {
                    self.advance_char();
                } else {
                    break;
                }
            }
            if self.starts_with("//") {
                while let Some(ch) = self.peek_char() {
                    self.advance_char();
                    if ch == '\n' {
                        break;
                    }
                }
                continue;
            }
            if self.starts_with("/*") {
                let start_span = SourceSpan::new(self.pos, self.pos + 2, self.line, self.col);
                self.advance_char();
                self.advance_char();
                let mut closed = false;
                while self.peek_char().is_some() {
                    if self.starts_with("*/") {
                        self.advance_char();
                        self.advance_char();
                        closed = true;
                        break;
                    }
                    self.advance_char();
                }
                if !closed {
                    return Err((start_span, "unterminated `/* ... */` block comment".into()));
                }
                continue;
            }
            break;
        }
        Ok(())
    }

    fn read_string_literal(&mut self, quote: char) -> Result<String, (SourceSpan, String)> {
        let start_pos = self.pos;
        let start_line = self.line;
        let start_col = self.col;
        self.advance_char();
        let mut out = String::new();

        while let Some(ch) = self.peek_char() {
            if ch == quote {
                self.advance_char();
                return Ok(out);
            }
            if ch == '\\' {
                self.advance_char();
                let Some(esc) = self.advance_char() else {
                    break;
                };
                match esc {
                    'n' => out.push('\n'),
                    'r' => out.push('\r'),
                    't' => out.push('\t'),
                    '\\' => out.push('\\'),
                    '"' => out.push('"'),
                    '\'' => out.push('\''),
                    '0' => out.push('\0'),
                    'u' if self.peek_char() == Some('{') => {
                        self.advance_char();
                        let mut hex = String::new();
                        while let Some(h) = self.peek_char() {
                            self.advance_char();
                            if h == '}' {
                                break;
                            }
                            hex.push(h);
                        }
                        let code = u32::from_str_radix(&hex, 16)
                            .ok()
                            .and_then(char::from_u32)
                            .ok_or_else(|| {
                                (
                                    SourceSpan::new(start_pos, self.pos, start_line, start_col),
                                    format!("invalid unicode escape `\\u{{{hex}}}`"),
                                )
                            })?;
                        out.push(code);
                    }
                    other => {
                        out.push('\\');
                        out.push(other);
                    }
                }
                continue;
            }
            out.push(ch);
            self.advance_char();
        }
        Err((
            SourceSpan::new(start_pos, self.pos, start_line, start_col),
            "unterminated string literal".into(),
        ))
    }

    fn read_jsonpath_literal(&mut self) -> Result<String, (SourceSpan, String)> {
        let start_pos = self.pos;
        let start_line = self.line;
        let start_col = self.col;
        let mut buf = String::new();
        let mut bracket_depth = 0i32;
        let mut in_quotes: Option<char> = None;

        while let Some(ch) = self.peek_char() {
            if let Some(q) = in_quotes {
                buf.push(ch);
                self.advance_char();
                if ch == '\\'
                    && let Some(next) = self.advance_char()
                {
                    buf.push(next);
                    continue;
                }
                if ch == q {
                    in_quotes = None;
                }
                continue;
            }

            if bracket_depth > 0 {
                if ch == '\'' || ch == '"' {
                    in_quotes = Some(ch);
                } else if ch == '[' {
                    bracket_depth += 1;
                } else if ch == ']' {
                    bracket_depth -= 1;
                }
                buf.push(ch);
                self.advance_char();
                continue;
            }

            if ch == '$' || ch == '.' || ch == '*' || ch == '_' || ch.is_ascii_alphanumeric() {
                // Stop if `..` range operator outside initial `$..` would be ambiguous? In JSONPath `$..foo` is recursive descent:
                buf.push(ch);
                self.advance_char();
            } else if ch == '[' {
                bracket_depth += 1;
                buf.push(ch);
                self.advance_char();
            } else {
                break;
            }
        }

        if bracket_depth != 0 || in_quotes.is_some() || buf == "$" && self.peek_char() == Some('{') {
            return Err((
                SourceSpan::new(start_pos, self.pos, start_line, start_col),
                format!("malformed JSONPath expression `{buf}`"),
            ));
        }
        Ok(buf)
    }

    fn read_number_literal(&mut self) -> Result<TokenKind, (SourceSpan, String)> {
        let start_pos = self.pos;
        let start_line = self.line;
        let start_col = self.col;
        let mut raw = String::new();
        let mut is_float = false;

        while let Some(ch) = self.peek_char() {
            if ch.is_ascii_digit() {
                raw.push(ch);
                self.advance_char();
            } else if ch == '_' {
                self.advance_char();
            } else if ch == '.' && !is_float && !self.starts_with("..") {
                let next_is_digit = self.src[self.pos + 1..]
                    .chars()
                    .next()
                    .is_some_and(|c| c.is_ascii_digit());
                if next_is_digit {
                    is_float = true;
                    raw.push('.');
                    self.advance_char();
                } else {
                    break;
                }
            } else {
                break;
            }
        }

        if is_float {
            let v = raw.parse::<f64>().map_err(|e| {
                (
                    SourceSpan::new(start_pos, self.pos, start_line, start_col),
                    format!("invalid float `{raw}`: {e}"),
                )
            })?;
            Ok(TokenKind::Float(v))
        } else {
            let v = raw.parse::<i64>().map_err(|e| {
                (
                    SourceSpan::new(start_pos, self.pos, start_line, start_col),
                    format!("invalid integer `{raw}`: {e}"),
                )
            })?;
            Ok(TokenKind::Int(v))
        }
    }

    fn read_identifier(&mut self) -> String {
        let start = self.pos;
        while let Some(ch) = self.peek_char() {
            if is_ident_continue(ch) {
                self.advance_char();
            } else {
                break;
            }
        }
        self.src[start..self.pos].to_owned()
    }

    fn read_operator_or_punct(
        &mut self,
        start_pos: usize,
        start_line: usize,
        start_col: usize,
    ) -> Result<TokenKind, (SourceSpan, String)> {
        let two = [
            ("|>", TokenKind::PipeGt),
            ("?.", TokenKind::QuestionDot),
            ("??", TokenKind::DoubleQuest),
            ("::", TokenKind::ColonColon),
            ("=>", TokenKind::FatArrow),
            ("..", TokenKind::DotDot),
            ("==", TokenKind::EqEq),
            ("!=", TokenKind::BangEq),
            ("<=", TokenKind::LtEq),
            (">=", TokenKind::GtEq),
            ("&&", TokenKind::AndAnd),
            ("||", TokenKind::OrOr),
        ];
        for (pat, kind) in two {
            if self.starts_with(pat) {
                self.advance_char();
                self.advance_char();
                return Ok(kind);
            }
        }

        let ch = self.advance_char().unwrap_or('\0');
        let single = match ch {
            '(' => TokenKind::LParen,
            ')' => TokenKind::RParen,
            '[' => TokenKind::LBracket,
            ']' => TokenKind::RBracket,
            '{' => TokenKind::LBrace,
            '}' => TokenKind::RBrace,
            ',' => TokenKind::Comma,
            ':' => TokenKind::Colon,
            ';' => TokenKind::Semi,
            '.' => TokenKind::Dot,
            '|' => TokenKind::Bar,
            '+' => TokenKind::Plus,
            '-' => TokenKind::Minus,
            '*' => TokenKind::Star,
            '/' => TokenKind::Slash,
            '%' => TokenKind::Percent,
            '!' => TokenKind::Bang,
            '=' => TokenKind::Eq,
            '<' => TokenKind::Lt,
            '>' => TokenKind::Gt,
            other => {
                return Err((
                    SourceSpan::new(start_pos, self.pos, start_line, start_col),
                    format!("unexpected character `{other}`"),
                ));
            }
        };
        Ok(single)
    }

    fn starts_with(&self, prefix: &str) -> bool {
        self.src[self.pos..].starts_with(prefix)
    }

    fn peek_char(&self) -> Option<char> {
        if self.pos >= self.bytes.len() {
            None
        } else {
            self.src[self.pos..].chars().next()
        }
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
}

fn is_ident_start(ch: char) -> bool {
    ch.is_ascii_alphabetic() || ch == '_'
}

fn is_ident_continue(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || ch == '_'
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lexes_pipes_jsonpath_tool_calls_and_comments() {
        let script = r#"
            // Filter open PRs
            let prs = tool::github_list_prs({ repo: "a/b" })$..items[?(@.open == true)];
            prs |> take(5)
        "#;
        let toks = tokenize_codeact(script).unwrap();
        assert!(toks.iter().any(|t| t.kind == TokenKind::ColonColon));
        assert!(toks.iter().any(|t| matches!(&t.kind, TokenKind::JsonPath(p) if p.contains("items"))));
        assert!(toks.iter().any(|t| t.kind == TokenKind::PipeGt));
    }
}
