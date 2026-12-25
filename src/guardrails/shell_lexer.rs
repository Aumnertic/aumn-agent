use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Error encountered while lexing a POSIX/Bash shell command string.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
pub enum ShellLexError {
    #[error("unterminated single quote starting at byte {offset}")]
    UnterminatedSingleQuote { offset: usize },

    #[error("unterminated double quote starting at byte {offset}")]
    UnterminatedDoubleQuote { offset: usize },

    #[error("unterminated ANSI-C `$'...'` quote starting at byte {offset}")]
    UnterminatedAnsiCQuote { offset: usize },

    #[error("unterminated command substitution `{delimiter}` starting at byte {offset}")]
    UnterminatedCommandSub {
        delimiter: &'static str,
        offset: usize,
    },

    #[error("unterminated parameter expansion `${{...}}` starting at byte {offset}")]
    UnterminatedParamExpansion { offset: usize },
}

/// Atomic fragment inside a shell word, tracking quoting and dynamic expansion boundaries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WordFragment {
    /// Unquoted literal characters.
    Unquoted(String),
    /// Single-quoted literal `'...'` (no expansion possible).
    SingleQuoted(String),
    /// Double-quoted text `"..."` (may coexist with adjacent expansion fragments).
    DoubleQuoted(String),
    /// ANSI-C `$'...'` string decoded from `\xHH` / `\NNN` escapes, flagged if hex/octal escapes were used.
    AnsiCQuoted {
        decoded: String,
        used_byte_escapes: bool,
    },
    /// Environment parameter reference `$VAR` or `${VAR:-fallback}`.
    VarExpansion {
        name: String,
        raw_expr: String,
        in_double_quotes: bool,
    },
    /// Nested command substitution `$(cmd)` or `` `cmd` ``.
    CommandSubstitution {
        command: String,
        backtick: bool,
        in_double_quotes: bool,
    },
    /// Arithmetic expansion `$((1 + 2))`.
    ArithmeticExpansion(String),
    /// Glob wildcard (`*`, `?`).
    Glob(char),
}

/// Composite shell word assembled from adjacent fragments without whitespace separation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ShellWord {
    pub raw: String,
    pub fragments: Vec<WordFragment>,
    pub start: usize,
    pub end: usize,
}

impl ShellWord {
    /// Reconstructs the static/decoded literal projection of the word for command identification.
    pub fn static_text(&self) -> String {
        let mut out = String::new();
        for frag in &self.fragments {
            match frag {
                WordFragment::Unquoted(s)
                | WordFragment::SingleQuoted(s)
                | WordFragment::DoubleQuoted(s) => out.push_str(s),
                WordFragment::AnsiCQuoted { decoded, .. } => out.push_str(decoded),
                WordFragment::Glob(c) => out.push(*c),
                WordFragment::VarExpansion { raw_expr, .. } => {
                    out.push('$');
                    out.push_str(raw_expr);
                }
                WordFragment::CommandSubstitution { command, .. } => {
                    out.push_str("$(");
                    out.push_str(command);
                    out.push(')');
                }
                WordFragment::ArithmeticExpansion(expr) => {
                    out.push_str("$((");
                    out.push_str(expr);
                    out.push_str("))");
                }
            }
        }
        out
    }

    pub fn has_dynamic_expansion(&self) -> bool {
        self.fragments.iter().any(|f| {
            matches!(
                f,
                WordFragment::VarExpansion { .. }
                    | WordFragment::CommandSubstitution { .. }
                    | WordFragment::ArithmeticExpansion(_)
            )
        })
    }

    pub fn used_ansi_byte_escapes(&self) -> bool {
        self.fragments.iter().any(|f| {
            matches!(
                f,
                WordFragment::AnsiCQuoted {
                    used_byte_escapes: true,
                    ..
                }
            )
        })
    }

    /// Checks whether this word is an unquoted leading `NAME=value` assignment.
    pub fn split_env_assignment(&self) -> Option<(String, String)> {
        let Some(WordFragment::Unquoted(first)) = self.fragments.first() else {
            return None;
        };
        let eq_idx = first.find('=')?;
        if eq_idx == 0 {
            return None;
        }
        let name = &first[..eq_idx];
        let mut chars = name.chars();
        let first_ch = chars.next()?;
        if !(first_ch.is_ascii_alphabetic() || first_ch == '_') {
            return None;
        }
        if !chars.all(|c| c.is_ascii_alphanumeric() || c == '_') {
            return None;
        }
        let full = self.static_text();
        let (_, val) = full.split_once('=')?;
        Some((name.to_string(), val.to_string()))
    }
}

/// Redirection operator kind in POSIX/Bash syntax.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum RedirectKind {
    Input,
    OutputTruncate,
    OutputClobber,
    OutputAppend,
    HereDoc,
    HereString,
    DupInput,
    DupOutput,
    ReadWrite,
    CombinedStdoutStderr,
    CombinedAppend,
}

/// Token stream emitted by `ShellLexer`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ShellToken {
    Word(ShellWord),
    Pipe,
    PipeStderr,
    AndIf,
    OrIf,
    Semicolon,
    Background,
    Newline,
    LParen,
    RParen,
    Redirect {
        fd: Option<u32>,
        kind: RedirectKind,
    },
    ProcessSub {
        is_input: bool,
        command: String,
    },
}

/// State-machine tokenizer for POSIX/Bash commands.
pub struct ShellLexer<'a> {
    input: &'a str,
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> ShellLexer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self {
            input,
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    pub fn tokenize(input: &'a str) -> Result<Vec<ShellToken>, ShellLexError> {
        let mut lexer = Self::new(input);
        let mut out = Vec::new();
        while let Some(tok) = lexer.next_token()? {
            out.push(tok);
        }
        Ok(out)
    }

    fn peek(&self) -> Option<char> {
        self.input[self.pos..].chars().next()
    }

    fn peek_byte_at(&self, offset: usize) -> Option<u8> {
        self.bytes.get(self.pos + offset).copied()
    }

    fn advance(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.pos += ch.len_utf8();
        Some(ch)
    }

    fn skip_horizontal_ws(&mut self) {
        loop {
            match self.peek() {
                Some(' ' | '\t' | '\r') => {
                    self.advance();
                }
                Some('\\') if self.peek_byte_at(1) == Some(b'\n') => {
                    self.pos += 2;
                }
                _ => break,
            }
        }
    }

    pub fn next_token(&mut self) -> Result<Option<ShellToken>, ShellLexError> {
        self.skip_horizontal_ws();
        let Some(ch) = self.peek() else {
            return Ok(None);
        };

        if ch == '#' {
            while let Some(c) = self.peek() {
                if c == '\n' {
                    break;
                }
                self.advance();
            }
            return self.next_token();
        }

        if ch == '\n' {
            self.advance();
            return Ok(Some(ShellToken::Newline));
        }

        // Process substitution `<(cmd)` or `>(cmd)`
        if (ch == '<' || ch == '>') && self.peek_byte_at(1) == Some(b'(') {
            let is_input = ch == '<';
            let start = self.pos;
            self.pos += 2;
            let cmd = self.consume_balanced_parens(start, "<(...)")?;
            return Ok(Some(ShellToken::ProcessSub {
                is_input,
                command: cmd,
            }));
        }

        if ch.is_ascii_digit()
            && let Some(redir) = self.try_lex_numbered_redirect()
        {
            return Ok(Some(redir));
        }

        match ch {
            '|' => {
                self.advance();
                if self.peek() == Some('|') {
                    self.advance();
                    return Ok(Some(ShellToken::OrIf));
                }
                if self.peek() == Some('&') {
                    self.advance();
                    return Ok(Some(ShellToken::PipeStderr));
                }
                return Ok(Some(ShellToken::Pipe));
            }
            '&' => {
                self.advance();
                if self.peek() == Some('&') {
                    self.advance();
                    return Ok(Some(ShellToken::AndIf));
                }
                if self.peek() == Some('>') {
                    self.advance();
                    let kind = if self.peek() == Some('>') {
                        self.advance();
                        RedirectKind::CombinedAppend
                    } else {
                        RedirectKind::CombinedStdoutStderr
                    };
                    return Ok(Some(ShellToken::Redirect { fd: None, kind }));
                }
                return Ok(Some(ShellToken::Background));
            }
            ';' => {
                self.advance();
                return Ok(Some(ShellToken::Semicolon));
            }
            '(' => {
                self.advance();
                return Ok(Some(ShellToken::LParen));
            }
            ')' => {
                self.advance();
                return Ok(Some(ShellToken::RParen));
            }
            '<' | '>' => {
                let kind = self.consume_redirect_op();
                return Ok(Some(ShellToken::Redirect { fd: None, kind }));
            }
            _ => {}
        }

        let word = self.lex_word()?;
        Ok(Some(ShellToken::Word(word)))
    }

    fn try_lex_numbered_redirect(&mut self) -> Option<ShellToken> {
        let mut offset = 0usize;
        while let Some(b) = self.peek_byte_at(offset) {
            if b.is_ascii_digit() {
                offset += 1;
            } else {
                break;
            }
        }
        let next = self.peek_byte_at(offset)?;
        if next != b'<' && next != b'>' {
            return None;
        }
        let fd: u32 = self.input[self.pos..self.pos + offset].parse().ok()?;
        self.pos += offset;
        let kind = self.consume_redirect_op();
        Some(ShellToken::Redirect { fd: Some(fd), kind })
    }

    fn consume_redirect_op(&mut self) -> RedirectKind {
        let ch = self.advance().unwrap_or('>');
        if ch == '<' {
            if self.peek() == Some('<') {
                self.advance();
                if self.peek() == Some('<') {
                    self.advance();
                    RedirectKind::HereString
                } else {
                    RedirectKind::HereDoc
                }
            } else if self.peek() == Some('&') {
                self.advance();
                RedirectKind::DupInput
            } else if self.peek() == Some('>') {
                self.advance();
                RedirectKind::ReadWrite
            } else {
                RedirectKind::Input
            }
        } else if self.peek() == Some('>') {
            self.advance();
            RedirectKind::OutputAppend
        } else if self.peek() == Some('&') {
            self.advance();
            RedirectKind::DupOutput
        } else if self.peek() == Some('|') {
            self.advance();
            RedirectKind::OutputClobber
        } else {
            RedirectKind::OutputTruncate
        }
    }

    fn lex_word(&mut self) -> Result<ShellWord, ShellLexError> {
        let start = self.pos;
        let mut fragments = Vec::new();
        let mut literal_buf = String::new();

        while let Some(ch) = self.peek() {
            if matches!(
                ch,
                ' ' | '\t' | '\r' | '\n' | '|' | '&' | ';' | '(' | ')' | '<' | '>'
            ) {
                break;
            }
            match ch {
                '\\' => {
                    self.advance();
                    if let Some(escaped) = self.advance()
                        && escaped != '\n'
                    {
                        literal_buf.push(escaped);
                    }
                }
                '\'' => {
                    flush_unquoted(&mut literal_buf, &mut fragments);
                    let q_start = self.pos;
                    self.advance();
                    let mut sq = String::new();
                    let mut closed = false;
                    while let Some(c) = self.advance() {
                        if c == '\'' {
                            closed = true;
                            break;
                        }
                        sq.push(c);
                    }
                    if !closed {
                        return Err(ShellLexError::UnterminatedSingleQuote { offset: q_start });
                    }
                    fragments.push(WordFragment::SingleQuoted(sq));
                }
                '"' => {
                    flush_unquoted(&mut literal_buf, &mut fragments);
                    self.lex_double_quoted(&mut fragments)?;
                }
                '$' if self.peek_byte_at(1) == Some(b'\'') => {
                    flush_unquoted(&mut literal_buf, &mut fragments);
                    let frag = self.lex_ansi_c_quoted()?;
                    fragments.push(frag);
                }
                '$' => {
                    flush_unquoted(&mut literal_buf, &mut fragments);
                    let frag = self.lex_dollar_expansion(false)?;
                    fragments.push(frag);
                }
                '`' => {
                    flush_unquoted(&mut literal_buf, &mut fragments);
                    let cmd = self.lex_backtick()?;
                    fragments.push(WordFragment::CommandSubstitution {
                        command: cmd,
                        backtick: true,
                        in_double_quotes: false,
                    });
                }
                '*' | '?' => {
                    flush_unquoted(&mut literal_buf, &mut fragments);
                    self.advance();
                    fragments.push(WordFragment::Glob(ch));
                }
                _ => {
                    self.advance();
                    literal_buf.push(ch);
                }
            }
        }
        flush_unquoted(&mut literal_buf, &mut fragments);
        let end = self.pos;
        Ok(ShellWord {
            raw: self.input[start..end].to_string(),
            fragments,
            start,
            end,
        })
    }

    fn lex_double_quoted(&mut self, fragments: &mut Vec<WordFragment>) -> Result<(), ShellLexError> {
        let q_start = self.pos;
        self.advance(); // `"`
        let mut buf = String::new();
        while let Some(ch) = self.peek() {
            match ch {
                '"' => {
                    self.advance();
                    if !buf.is_empty() || fragments.is_empty() {
                        fragments.push(WordFragment::DoubleQuoted(buf));
                    }
                    return Ok(());
                }
                '\\' => {
                    self.advance();
                    if let Some(esc) = self.advance() {
                        if matches!(esc, '$' | '`' | '"' | '\\') {
                            buf.push(esc);
                        } else if esc != '\n' {
                            buf.push('\\');
                            buf.push(esc);
                        }
                    }
                }
                '$' => {
                    if !buf.is_empty() {
                        fragments.push(WordFragment::DoubleQuoted(std::mem::take(&mut buf)));
                    }
                    let frag = self.lex_dollar_expansion(true)?;
                    fragments.push(frag);
                }
                '`' => {
                    if !buf.is_empty() {
                        fragments.push(WordFragment::DoubleQuoted(std::mem::take(&mut buf)));
                    }
                    let cmd = self.lex_backtick()?;
                    fragments.push(WordFragment::CommandSubstitution {
                        command: cmd,
                        backtick: true,
                        in_double_quotes: true,
                    });
                }
                _ => {
                    self.advance();
                    buf.push(ch);
                }
            }
        }
        Err(ShellLexError::UnterminatedDoubleQuote { offset: q_start })
    }

    fn lex_ansi_c_quoted(&mut self) -> Result<WordFragment, ShellLexError> {
        let q_start = self.pos;
        self.pos += 2; // `$'`
        let mut decoded = String::new();
        let mut used_byte_escapes = false;
        while let Some(ch) = self.advance() {
            if ch == '\'' {
                return Ok(WordFragment::AnsiCQuoted {
                    decoded,
                    used_byte_escapes,
                });
            }
            if ch == '\\' {
                let Some(esc) = self.advance() else {
                    break;
                };
                match esc {
                    'n' => decoded.push('\n'),
                    'r' => decoded.push('\r'),
                    't' => decoded.push('\t'),
                    '\\' => decoded.push('\\'),
                    '\'' => decoded.push('\''),
                    '"' => decoded.push('"'),
                    'x' => {
                        used_byte_escapes = true;
                        let mut hex = String::new();
                        for _ in 0..2 {
                            if let Some(h) = self.peek()
                                && h.is_ascii_hexdigit()
                            {
                                hex.push(h);
                                self.advance();
                            }
                        }
                        if let Ok(b) = u8::from_str_radix(&hex, 16) {
                            decoded.push(b as char);
                        }
                    }
                    d if ('0'..='7').contains(&d) => {
                        used_byte_escapes = true;
                        let mut oct = String::from(d);
                        for _ in 0..2 {
                            if let Some(o) = self.peek()
                                && ('0'..='7').contains(&o)
                            {
                                oct.push(o);
                                self.advance();
                            }
                        }
                        if let Ok(b) = u8::from_str_radix(&oct, 8) {
                            decoded.push(b as char);
                        }
                    }
                    other => decoded.push(other),
                }
            } else {
                decoded.push(ch);
            }
        }
        Err(ShellLexError::UnterminatedAnsiCQuote { offset: q_start })
    }

    fn lex_dollar_expansion(&mut self, in_dq: bool) -> Result<WordFragment, ShellLexError> {
        let start = self.pos;
        self.advance(); // `$`
        if self.peek() == Some('(') {
            self.advance();
            if self.peek() == Some('(') {
                self.advance();
                let expr_start = self.pos;
                let mut depth = 1usize;
                while let Some(ch) = self.advance() {
                    if ch == '(' && self.peek() == Some('(') {
                        self.advance();
                        depth += 1;
                    } else if ch == ')' && self.peek() == Some(')') {
                        depth -= 1;
                        if depth == 0 {
                            let expr = self.input[expr_start..self.pos - 1].to_string();
                            self.advance();
                            return Ok(WordFragment::ArithmeticExpansion(expr));
                        }
                        self.advance();
                    }
                }
                return Err(ShellLexError::UnterminatedCommandSub {
                    delimiter: "$((...))",
                    offset: start,
                });
            }
            let cmd = self.consume_balanced_parens(start, "$(...)")?;
            return Ok(WordFragment::CommandSubstitution {
                command: cmd,
                backtick: false,
                in_double_quotes: in_dq,
            });
        }
        if self.peek() == Some('{') {
            self.advance();
            let inner_start = self.pos;
            let mut depth = 1usize;
            while let Some(ch) = self.advance() {
                if ch == '{' {
                    depth += 1;
                } else if ch == '}' {
                    depth -= 1;
                    if depth == 0 {
                        let raw_expr = self.input[inner_start..self.pos - 1].to_string();
                        let name: String = raw_expr
                            .chars()
                            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
                            .collect();
                        return Ok(WordFragment::VarExpansion {
                            name,
                            raw_expr: format!("{{{raw_expr}}}"),
                            in_double_quotes: in_dq,
                        });
                    }
                }
            }
            return Err(ShellLexError::UnterminatedParamExpansion { offset: start });
        }
        let name_start = self.pos;
        if let Some(special) = self.peek()
            && matches!(special, '?' | '$' | '!' | '@' | '*' | '#' | '-')
        {
            self.advance();
            let s = special.to_string();
            return Ok(WordFragment::VarExpansion {
                name: s.clone(),
                raw_expr: s,
                in_double_quotes: in_dq,
            });
        }
        while let Some(ch) = self.peek() {
            if ch.is_ascii_alphanumeric() || ch == '_' {
                self.advance();
            } else {
                break;
            }
        }
        if self.pos == name_start {
            return if in_dq {
                Ok(WordFragment::DoubleQuoted("$".to_string()))
            } else {
                Ok(WordFragment::Unquoted("$".to_string()))
            };
        }
        let name = self.input[name_start..self.pos].to_string();
        Ok(WordFragment::VarExpansion {
            raw_expr: name.clone(),
            name,
            in_double_quotes: in_dq,
        })
    }

    fn lex_backtick(&mut self) -> Result<String, ShellLexError> {
        let start = self.pos;
        self.advance();
        let mut cmd = String::new();
        while let Some(ch) = self.advance() {
            if ch == '`' {
                return Ok(cmd);
            }
            if ch == '\\'
                && let Some(esc) = self.advance()
            {
                if matches!(esc, '`' | '$' | '\\') {
                    cmd.push(esc);
                } else {
                    cmd.push('\\');
                    cmd.push(esc);
                }
                continue;
            }
            cmd.push(ch);
        }
        Err(ShellLexError::UnterminatedCommandSub {
            delimiter: "`...`",
            offset: start,
        })
    }

    fn consume_balanced_parens(
        &mut self,
        start: usize,
        delimiter: &'static str,
    ) -> Result<String, ShellLexError> {
        let inner_start = self.pos;
        let mut depth = 1usize;
        let mut in_sq = false;
        let mut in_dq = false;
        while let Some(ch) = self.advance() {
            if ch == '\\' && !in_sq {
                self.advance();
                continue;
            }
            if ch == '\'' && !in_dq {
                in_sq = !in_sq;
            } else if ch == '"' && !in_sq {
                in_dq = !in_dq;
            } else if !in_sq && !in_dq {
                if ch == '(' {
                    depth += 1;
                } else if ch == ')' {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(self.input[inner_start..self.pos - 1].to_string());
                    }
                }
            }
        }
        Err(ShellLexError::UnterminatedCommandSub {
            delimiter,
            offset: start,
        })
    }
}

fn flush_unquoted(buf: &mut String, fragments: &mut Vec<WordFragment>) {
    if !buf.is_empty() {
        fragments.push(WordFragment::Unquoted(std::mem::take(buf)));
    }
}
