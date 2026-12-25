//! Pure-Rust tolerant HTML5 state-machine tokenizer.
//!
//! Converts raw, potentially malformed HTML5 streams into structured [`HtmlToken`] sequences
//! annotated with exact byte/line/column [`SourceSpan`] provenance. Supports dynamic content
//! model switching (`Data`, `Rcdata`, `RawText`, `ScriptData`, `Plaintext`) driven by the
//! HTML5 tree builder or standalone tag heuristics.

use serde::{Deserialize, Serialize};

use crate::computer_use::entities::{decode_attribute_entities, decode_html_entities};

/// 1-based line/column and 0-based byte offset in the input HTML source.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct SourcePosition {
    pub byte_offset: usize,
    pub line: u32,
    pub column: u32,
}

impl SourcePosition {
    pub const fn start() -> Self {
        Self {
            byte_offset: 0,
            line: 1,
            column: 1,
        }
    }
}

/// Half-open byte span `[start, end)` with line/column coordinates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
pub struct SourceSpan {
    pub start: SourcePosition,
    pub end: SourcePosition,
}

impl SourceSpan {
    pub const fn new(start: SourcePosition, end: SourcePosition) -> Self {
        Self { start, end }
    }

    pub const fn byte_len(&self) -> usize {
        self.end.byte_offset.saturating_sub(self.start.byte_offset)
    }
}

/// Attribute quote style observed in source markup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuoteStyle {
    Double,
    Single,
    Unquoted,
    Empty,
}

/// A parsed HTML tag attribute.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeToken {
    pub name: String,
    pub value: String,
    pub quote_style: QuoteStyle,
    pub span: SourceSpan,
}

/// Tokenizer content-model mode per WHATWG HTML5 §13.2.5.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ContentModelFlag {
    #[default]
    Data,
    /// `<title>`, `<textarea>` — decodes entities, terminates only on matching end tag.
    Rcdata,
    /// `<style>`, `<xmp>`, `<iframe>`, `<noembed>`, `<noframes>`, `<noscript>` — no entities.
    RawText,
    /// `<script>` — handles `<!--` script data escaped states and `</script>` termination.
    ScriptData,
    /// `<plaintext>` — consumes remainder of input as literal text.
    Plaintext,
}

/// Distinct HTML5 lexical token payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HtmlTokenKind {
    Doctype {
        name: Option<String>,
        public_id: Option<String>,
        system_id: Option<String>,
        force_quirks: bool,
    },
    StartTag {
        name: String,
        attrs: Vec<AttributeToken>,
        self_closing: bool,
    },
    EndTag {
        name: String,
    },
    Text(String),
    Comment(String),
    Cdata(String),
    Eof,
}

/// An emitted HTML5 token paired with its source span.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HtmlToken {
    pub kind: HtmlTokenKind,
    pub span: SourceSpan,
}

/// Configuration for the HTML5 tokenizer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TokenizerConfig {
    /// Automatically switch into `ScriptData` / `RawText` / `Rcdata` when encountering
    /// `<script>`, `<style>`, `<title>`, `<textarea>`, etc. without requiring external calls.
    pub auto_switch_raw_states: bool,
    /// Maximum number of attributes retained per start tag to guard pathological inputs.
    pub max_attributes_per_tag: usize,
    /// Replace U+0000 NULL bytes with U+FFFD per HTML5 preprocessing rules.
    pub replace_null_chars: bool,
    /// Normalize `\r\n` and standalone `\r` to `\n`.
    pub normalize_newlines: bool,
}

impl Default for TokenizerConfig {
    fn default() -> Self {
        Self {
            auto_switch_raw_states: true,
            max_attributes_per_tag: 256,
            replace_null_chars: true,
            normalize_newlines: true,
        }
    }
}

/// Streaming pure-Rust HTML5 state-machine tokenizer.
pub struct HtmlTokenizer<'a> {
    input: &'a str,
    cursor: usize,
    line: u32,
    column: u32,
    mode: ContentModelFlag,
    last_start_tag: Option<String>,
    emitted_eof: bool,
    config: TokenizerConfig,
}

impl<'a> HtmlTokenizer<'a> {
    pub fn new(input: &'a str) -> Self {
        Self::with_config(input, TokenizerConfig::default())
    }

    pub fn with_config(input: &'a str, config: TokenizerConfig) -> Self {
        Self {
            input,
            cursor: 0,
            line: 1,
            column: 1,
            mode: ContentModelFlag::Data,
            last_start_tag: None,
            emitted_eof: false,
            config,
        }
    }

    /// Override the active content model flag (used by the HTML5 tree builder, e.g. for SVG/foreign content).
    pub fn set_content_model(&mut self, mode: ContentModelFlag, matching_tag: Option<String>) {
        self.mode = mode;
        if let Some(tag) = matching_tag {
            self.last_start_tag = Some(tag.to_ascii_lowercase());
        }
    }

    pub fn position(&self) -> SourcePosition {
        SourcePosition {
            byte_offset: self.cursor,
            line: self.line,
            column: self.column,
        }
    }

    /// Tokenize the entire input stream into a `Vec<HtmlToken>` (including the terminal `Eof`).
    pub fn tokenize_all(mut self) -> Vec<HtmlToken> {
        let mut tokens = Vec::new();
        loop {
            let tok = self.next_token();
            let is_eof = matches!(tok.kind, HtmlTokenKind::Eof);
            tokens.push(tok);
            if is_eof {
                break;
            }
        }
        tokens
    }

    /// Pull the next [`HtmlToken`] from the input stream.
    pub fn next_token(&mut self) -> HtmlToken {
        if self.cursor >= self.input.len() {
            let pos = self.position();
            self.emitted_eof = true;
            return HtmlToken {
                kind: HtmlTokenKind::Eof,
                span: SourceSpan::new(pos, pos),
            };
        }

        match self.mode {
            ContentModelFlag::Plaintext => self.consume_plaintext(),
            ContentModelFlag::Rcdata => self.consume_raw_or_rcdata(true),
            ContentModelFlag::RawText => self.consume_raw_or_rcdata(false),
            ContentModelFlag::ScriptData => self.consume_script_data(),
            ContentModelFlag::Data => self.consume_data_state(),
        }
    }

    fn peek_char(&self) -> Option<char> {
        self.input[self.cursor..].chars().next()
    }

    fn starts_with_ignore_case(&self, ascii_lit: &str) -> bool {
        let rem = &self.input[self.cursor..];
        rem.len() >= ascii_lit.len()
            && rem.is_char_boundary(ascii_lit.len())
            && rem[..ascii_lit.len()].eq_ignore_ascii_case(ascii_lit)
    }

    fn bump_char(&mut self) -> Option<char> {
        let ch = self.peek_char()?;
        self.cursor += ch.len_utf8();
        if ch == '\r' {
            if self.input[self.cursor..].starts_with('\n') {
                self.cursor += 1;
            }
            self.line += 1;
            self.column = 1;
            return Some(if self.config.normalize_newlines {
                '\n'
            } else {
                '\r'
            });
        }
        if ch == '\n' {
            self.line += 1;
            self.column = 1;
        } else {
            self.column += 1;
        }
        if ch == '\0' && self.config.replace_null_chars {
            Some('\u{FFFD}')
        } else {
            Some(ch)
        }
    }

    fn advance_bytes_ascii(&mut self, count: usize) {
        for _ in 0..count {
            let _ = self.bump_char();
        }
    }

    fn sanitize_raw_slice(&self, raw: &str) -> String {
        let mut out = String::with_capacity(raw.len());
        let mut chars = raw.chars().peekable();
        while let Some(ch) = chars.next() {
            if ch == '\r' && self.config.normalize_newlines {
                if chars.peek() == Some(&'\n') {
                    let _ = chars.next();
                }
                out.push('\n');
            } else if ch == '\0' && self.config.replace_null_chars {
                out.push('\u{FFFD}');
            } else {
                out.push(ch);
            }
        }
        out
    }

    fn consume_plaintext(&mut self) -> HtmlToken {
        let start = self.position();
        let mut buf = String::with_capacity(self.input.len() - self.cursor);
        while let Some(ch) = self.bump_char() {
            buf.push(ch);
        }
        HtmlToken {
            kind: HtmlTokenKind::Text(buf),
            span: SourceSpan::new(start, self.position()),
        }
    }

    /// Check whether `self.cursor` currently points at a closing tag `</tag>` matching `expected_tag`.
    fn at_matching_raw_end_tag(&self, expected_tag: &str) -> bool {
        let rem = &self.input[self.cursor..];
        if !rem.starts_with("</") {
            return false;
        }
        let after_slash = &rem[2..];
        if after_slash.len() < expected_tag.len()
            || !after_slash.is_char_boundary(expected_tag.len())
            || !after_slash[..expected_tag.len()].eq_ignore_ascii_case(expected_tag)
        {
            return false;
        }
        let rest = after_slash[expected_tag.len()..].as_bytes();
        match rest.first().copied() {
            Some(b'\t' | b'\n' | b'\x0C' | b'\r' | b' ' | b'/' | b'>') => true,
            _ => false,
        }
    }

    fn consume_raw_or_rcdata(&mut self, decode_entities: bool) -> HtmlToken {
        let target = self
            .last_start_tag
            .clone()
            .unwrap_or_else(|| "style".to_owned());
        if self.at_matching_raw_end_tag(&target) {
            self.mode = ContentModelFlag::Data;
            return self.consume_tag_open();
        }

        let start = self.position();
        let start_byte = self.cursor;
        while self.cursor < self.input.len() {
            if self.at_matching_raw_end_tag(&target) {
                break;
            }
            let _ = self.bump_char();
        }
        let raw = self.sanitize_raw_slice(&self.input[start_byte..self.cursor]);
        let text = if decode_entities {
            decode_html_entities(&raw)
        } else {
            raw
        };
        HtmlToken {
            kind: HtmlTokenKind::Text(text),
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn consume_script_data(&mut self) -> HtmlToken {
        let target = self
            .last_start_tag
            .clone()
            .unwrap_or_else(|| "script".to_owned());
        if self.at_matching_raw_end_tag(&target) {
            self.mode = ContentModelFlag::Data;
            return self.consume_tag_open();
        }

        let start = self.position();
        let start_byte = self.cursor;
        let mut escaped_comment = false;
        let mut double_escaped = false;

        while self.cursor < self.input.len() {
            if !double_escaped && self.at_matching_raw_end_tag(&target) {
                break;
            }
            if !escaped_comment && self.input[self.cursor..].starts_with("<!--") {
                escaped_comment = true;
                self.advance_bytes_ascii(4);
                continue;
            }
            if escaped_comment && self.input[self.cursor..].starts_with("-->") {
                escaped_comment = false;
                double_escaped = false;
                self.advance_bytes_ascii(3);
                continue;
            }
            if escaped_comment && !double_escaped && self.starts_with_ignore_case("<script") {
                let after = self.input.as_bytes().get(self.cursor + 7).copied();
                if matches!(
                    after,
                    Some(b'\t' | b'\n' | b'\x0C' | b'\r' | b' ' | b'/' | b'>')
                ) {
                    double_escaped = true;
                }
            } else if double_escaped && self.at_matching_raw_end_tag("script") {
                double_escaped = false;
            }
            let _ = self.bump_char();
        }

        let text = self.sanitize_raw_slice(&self.input[start_byte..self.cursor]);
        HtmlToken {
            kind: HtmlTokenKind::Text(text),
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn consume_data_state(&mut self) -> HtmlToken {
        if self.input.as_bytes()[self.cursor] == b'<' {
            return self.consume_tag_open();
        }

        let start = self.position();
        let start_byte = self.cursor;
        while self.cursor < self.input.len() && self.input.as_bytes()[self.cursor] != b'<' {
            let _ = self.bump_char();
        }
        let raw = self.sanitize_raw_slice(&self.input[start_byte..self.cursor]);
        let decoded = decode_html_entities(&raw);
        HtmlToken {
            kind: HtmlTokenKind::Text(decoded),
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn consume_tag_open(&mut self) -> HtmlToken {
        let start = self.position();
        // Consume '<'
        let _ = self.bump_char();
        let Some(next) = self.peek_char() else {
            return HtmlToken {
                kind: HtmlTokenKind::Text("<".to_owned()),
                span: SourceSpan::new(start, self.position()),
            };
        };

        match next {
            '!' => self.consume_markup_declaration(start),
            '?' => self.consume_bogus_comment(start),
            '/' => self.consume_end_tag(start),
            ch if ch.is_ascii_alphabetic() => self.consume_start_tag(start),
            _ => {
                // Bare '<' followed by space/digit/etc. is treated as literal '<' text per HTML5
                HtmlToken {
                    kind: HtmlTokenKind::Text("<".to_owned()),
                    span: SourceSpan::new(start, self.position()),
                }
            }
        }
    }

    fn consume_markup_declaration(&mut self, start: SourcePosition) -> HtmlToken {
        // Consume '!'
        let _ = self.bump_char();

        if self.input[self.cursor..].starts_with("--") {
            self.advance_bytes_ascii(2);
            return self.consume_comment(start);
        }

        if self.starts_with_ignore_case("DOCTYPE") {
            self.advance_bytes_ascii(7);
            return self.consume_doctype(start);
        }

        if self.input[self.cursor..].starts_with("[CDATA[") {
            self.advance_bytes_ascii(7);
            return self.consume_cdata(start);
        }

        self.consume_bogus_comment(start)
    }

    fn consume_comment(&mut self, start: SourcePosition) -> HtmlToken {
        // Handle abrupt close <!--> and <!--->
        if self.input[self.cursor..].starts_with('>') {
            let _ = self.bump_char();
            return HtmlToken {
                kind: HtmlTokenKind::Comment(String::new()),
                span: SourceSpan::new(start, self.position()),
            };
        }
        if self.input[self.cursor..].starts_with("->") {
            self.advance_bytes_ascii(2);
            return HtmlToken {
                kind: HtmlTokenKind::Comment(String::new()),
                span: SourceSpan::new(start, self.position()),
            };
        }

        let content_start = self.cursor;
        let mut content_end = self.input.len();

        while self.cursor < self.input.len() {
            if self.input[self.cursor..].starts_with("-->") {
                content_end = self.cursor;
                self.advance_bytes_ascii(3);
                break;
            }
            if self.input[self.cursor..].starts_with("--!>") {
                content_end = self.cursor;
                self.advance_bytes_ascii(4);
                break;
            }
            content_end = self.cursor + self.peek_char().map_or(0, char::len_utf8);
            let _ = self.bump_char();
        }

        let text = self.sanitize_raw_slice(&self.input[content_start..content_end]);
        HtmlToken {
            kind: HtmlTokenKind::Comment(text),
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn consume_cdata(&mut self, start: SourcePosition) -> HtmlToken {
        let content_start = self.cursor;
        let mut content_end = self.input.len();
        while self.cursor < self.input.len() {
            if self.input[self.cursor..].starts_with("]]>") {
                content_end = self.cursor;
                self.advance_bytes_ascii(3);
                break;
            }
            content_end = self.cursor + self.peek_char().map_or(0, char::len_utf8);
            let _ = self.bump_char();
        }
        let body = self.sanitize_raw_slice(&self.input[content_start..content_end]);
        HtmlToken {
            kind: HtmlTokenKind::Cdata(body),
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn consume_bogus_comment(&mut self, start: SourcePosition) -> HtmlToken {
        let content_start = self.cursor;
        let mut content_end = self.cursor;
        while let Some(ch) = self.peek_char() {
            if ch == '>' {
                content_end = self.cursor;
                let _ = self.bump_char();
                break;
            }
            let _ = self.bump_char();
            content_end = self.cursor;
        }
        let body = self.sanitize_raw_slice(&self.input[content_start..content_end]);
        HtmlToken {
            kind: HtmlTokenKind::Comment(body),
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn skip_ascii_whitespace(&mut self) {
        while let Some(ch) = self.peek_char() {
            if ch.is_ascii_whitespace() {
                let _ = self.bump_char();
            } else {
                break;
            }
        }
    }

    fn consume_quoted_or_bare_doctype_id(&mut self) -> Option<String> {
        self.skip_ascii_whitespace();
        let quote = self.peek_char()?;
        if quote != '"' && quote != '\'' {
            return None;
        }
        let _ = self.bump_char();
        let mut val = String::new();
        while let Some(ch) = self.peek_char() {
            if ch == quote || ch == '>' {
                if ch == quote {
                    let _ = self.bump_char();
                }
                break;
            }
            if let Some(bumped) = self.bump_char() {
                val.push(bumped);
            }
        }
        Some(val)
    }

    fn consume_doctype(&mut self, start: SourcePosition) -> HtmlToken {
        let mut force_quirks = false;
        let had_space = self.peek_char().is_some_and(|c| c.is_ascii_whitespace());
        self.skip_ascii_whitespace();

        if !had_space && self.peek_char() != Some('>') {
            force_quirks = true;
        }

        let mut name = String::new();
        while let Some(ch) = self.peek_char() {
            if ch.is_ascii_whitespace() || ch == '>' {
                break;
            }
            if let Some(bumped) = self.bump_char() {
                name.push(bumped.to_ascii_lowercase());
            }
        }
        let doc_name = if name.is_empty() {
            force_quirks = true;
            None
        } else {
            Some(name)
        };

        self.skip_ascii_whitespace();
        let mut public_id = None;
        let mut system_id = None;

        if self.starts_with_ignore_case("PUBLIC") {
            self.advance_bytes_ascii(6);
            public_id = self.consume_quoted_or_bare_doctype_id();
            if public_id.is_none() {
                force_quirks = true;
            } else {
                system_id = self.consume_quoted_or_bare_doctype_id();
            }
        } else if self.starts_with_ignore_case("SYSTEM") {
            self.advance_bytes_ascii(6);
            system_id = self.consume_quoted_or_bare_doctype_id();
            if system_id.is_none() {
                force_quirks = true;
            }
        }

        while let Some(ch) = self.bump_char() {
            if ch == '>' {
                break;
            }
        }

        HtmlToken {
            kind: HtmlTokenKind::Doctype {
                name: doc_name,
                public_id,
                system_id,
                force_quirks,
            },
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn consume_end_tag(&mut self, start: SourcePosition) -> HtmlToken {
        // Consume '/'
        let _ = self.bump_char();
        let Some(next) = self.peek_char() else {
            return HtmlToken {
                kind: HtmlTokenKind::Text("</".to_owned()),
                span: SourceSpan::new(start, self.position()),
            };
        };

        if next == '>' {
            let _ = self.bump_char();
            // Empty end tag </> ignored as empty comment per HTML5 error recovery
            return HtmlToken {
                kind: HtmlTokenKind::Comment(String::new()),
                span: SourceSpan::new(start, self.position()),
            };
        }

        if !next.is_ascii_alphabetic() {
            return self.consume_bogus_comment(start);
        }

        let mut tag_name = String::new();
        while let Some(ch) = self.peek_char() {
            if ch.is_ascii_whitespace() || ch == '/' || ch == '>' {
                break;
            }
            if let Some(bumped) = self.bump_char() {
                tag_name.push(bumped.to_ascii_lowercase());
            }
        }

        // Discard any stray attributes inside end tag until '>'
        let mut quote: Option<char> = None;
        while let Some(ch) = self.bump_char() {
            if let Some(q) = quote {
                if ch == q {
                    quote = None;
                }
            } else if ch == '"' || ch == '\'' {
                quote = Some(ch);
            } else if ch == '>' {
                break;
            }
        }

        HtmlToken {
            kind: HtmlTokenKind::EndTag { name: tag_name },
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn consume_start_tag(&mut self, start: SourcePosition) -> HtmlToken {
        let mut tag_name = String::new();
        while let Some(ch) = self.peek_char() {
            if ch.is_ascii_whitespace() || ch == '/' || ch == '>' {
                break;
            }
            if let Some(bumped) = self.bump_char() {
                tag_name.push(bumped.to_ascii_lowercase());
            }
        }

        let mut attrs: Vec<AttributeToken> = Vec::new();
        let mut self_closing = false;

        loop {
            self.skip_ascii_whitespace();
            let Some(ch) = self.peek_char() else {
                break;
            };

            if ch == '>' {
                let _ = self.bump_char();
                break;
            }

            if ch == '/' {
                let _ = self.bump_char();
                if self.peek_char() == Some('>') {
                    let _ = self.bump_char();
                    self_closing = true;
                    break;
                }
                continue;
            }

            let attr = self.consume_single_attribute();
            if !attr.name.is_empty()
                && attrs.len() < self.config.max_attributes_per_tag
                && !attrs.iter().any(|existing| existing.name == attr.name)
            {
                attrs.push(attr);
            }
        }

        if self.config.auto_switch_raw_states && !self_closing {
            self.apply_auto_raw_switch(&tag_name);
        }

        HtmlToken {
            kind: HtmlTokenKind::StartTag {
                name: tag_name,
                attrs,
                self_closing,
            },
            span: SourceSpan::new(start, self.position()),
        }
    }

    fn apply_auto_raw_switch(&mut self, tag_name: &str) {
        match tag_name {
            "script" => {
                self.mode = ContentModelFlag::ScriptData;
                self.last_start_tag = Some(tag_name.to_owned());
            }
            "style" | "xmp" | "iframe" | "noembed" | "noframes" => {
                self.mode = ContentModelFlag::RawText;
                self.last_start_tag = Some(tag_name.to_owned());
            }
            "title" | "textarea" => {
                self.mode = ContentModelFlag::Rcdata;
                self.last_start_tag = Some(tag_name.to_owned());
            }
            "plaintext" => {
                self.mode = ContentModelFlag::Plaintext;
                self.last_start_tag = Some(tag_name.to_owned());
            }
            _ => {}
        }
    }

    fn consume_single_attribute(&mut self) -> AttributeToken {
        let attr_start = self.position();
        let mut name = String::new();

        // Attribute name state (first character may even be '=' in malformed markup if preceded by nothing)
        let mut first = true;
        while let Some(ch) = self.peek_char() {
            if ch.is_ascii_whitespace() || ch == '/' || ch == '>' || (!first && ch == '=') {
                break;
            }
            first = false;
            if let Some(bumped) = self.bump_char() {
                name.push(bumped.to_ascii_lowercase());
            }
        }

        self.skip_ascii_whitespace();

        if self.peek_char() != Some('=') {
            return AttributeToken {
                name,
                value: String::new(),
                quote_style: QuoteStyle::Empty,
                span: SourceSpan::new(attr_start, self.position()),
            };
        }

        // Consume '='
        let _ = self.bump_char();
        self.skip_ascii_whitespace();

        let (raw_val, quote_style) = match self.peek_char() {
            Some(q @ ('"' | '\'')) => {
                let _ = self.bump_char();
                let mut val = String::new();
                while let Some(ch) = self.bump_char() {
                    if ch == q {
                        break;
                    }
                    val.push(ch);
                }
                let style = if q == '"' {
                    QuoteStyle::Double
                } else {
                    QuoteStyle::Single
                };
                (val, style)
            }
            Some('>') | None => (String::new(), QuoteStyle::Empty),
            Some(_) => {
                let mut val = String::new();
                while let Some(ch) = self.peek_char() {
                    if ch.is_ascii_whitespace() || ch == '>' {
                        break;
                    }
                    if let Some(bumped) = self.bump_char() {
                        val.push(bumped);
                    }
                }
                (val, QuoteStyle::Unquoted)
            }
        };

        let decoded_value = decode_attribute_entities(&raw_val);
        AttributeToken {
            name,
            value: decoded_value,
            quote_style,
            span: SourceSpan::new(attr_start, self.position()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tokenizes_malformed_attributes_and_raw_script() {
        let html = r#"<!DOCTYPE html><div id="main" data-url=https://ex.com?a=1&copy=2 disabled id="dup"><script>if (a < b && c > d) { console.log("<div>"); }</script><p>Hello &amp; world</p></div>"#;
        let tokens = HtmlTokenizer::new(html).tokenize_all();

        assert!(matches!(tokens[0].kind, HtmlTokenKind::Doctype { .. }));
        match &tokens[1].kind {
            HtmlTokenKind::StartTag { name, attrs, .. } => {
                assert_eq!(name, "div");
                // Duplicate `id` ignored per HTML5 spec (first wins)
                assert_eq!(attrs.len(), 3);
                assert_eq!(attrs[0].name, "id");
                assert_eq!(attrs[0].value, "main");
                assert_eq!(attrs[1].value, "https://ex.com?a=1&copy=2");
                assert_eq!(attrs[2].name, "disabled");
            }
            other => panic!("expected div StartTag, got {other:?}"),
        }
        // Script body preserved verbatim without splitting on `<div>` or `< b`
        assert!(tokens.iter().any(|t| matches!(
            &t.kind,
            HtmlTokenKind::Text(s) if s.contains("console.log(\"<div>\")")
        )));
    }

    #[test]
    fn handles_abrupt_comments_and_rcdata_textarea() {
        let html = "<!--><!-- normal comment --><textarea><b>&lt;escaped&gt;</b></textarea>";
        let tokens = HtmlTokenizer::new(html).tokenize_all();
        assert!(matches!(&tokens[0].kind, HtmlTokenKind::Comment(c) if c.is_empty()));
        assert!(matches!(&tokens[1].kind, HtmlTokenKind::Comment(c) if c == " normal comment "));
        assert!(tokens.iter().any(|t| matches!(
            &t.kind,
            HtmlTokenKind::Text(s) if s == "<b><escaped></b>"
        )));
    }
}
