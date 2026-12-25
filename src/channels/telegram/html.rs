//! Pure programmatic Markdown-to-Telegram-HTML renderer and tag-balanced 4096-char splitter.
//!
//! Converts model CommonMark/GFM responses into Telegram Bot API `HTML` (`<b>`, `<i>`, `<u>`,
//! `<s>`, `<tg-spoiler>`, `<code>`, `<pre>`, `<pre><code class="language-...">`, `<a href="...">`,
//! `<blockquote>`) while escaping all raw `&`, `<`, `>` outside generated tags and keeping every
//! 4096-character message part strictly tag-balanced.

#[derive(Debug, Clone, PartialEq, Eq)]
struct OpenTag {
    close_name: &'static str,
    open_markup: String,
}

impl OpenTag {
    fn close_markup(&self) -> String {
        format!("</{}>", self.close_name)
    }
}

pub fn escape_html_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            _ => out.push(ch),
        }
    }
    out
}

fn escape_html_attr(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            _ => out.push(ch),
        }
    }
    out
}

fn sanitize_code_lang(info: &str) -> Option<&str> {
    let token = info.split_whitespace().next().unwrap_or("").trim();
    if token.is_empty() || token.len() > 32 {
        return None;
    }
    token
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'+' | b'#' | b'.'))
        .then_some(token)
}

fn is_safe_link_url(url: &str) -> bool {
    let trimmed = url.trim();
    if trimmed.is_empty()
        || trimmed.chars().any(char::is_whitespace)
        || trimmed.chars().count() > 2048
    {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    (lower.starts_with("http://") && trimmed.len() > "http://".len())
        || (lower.starts_with("https://") && trimmed.len() > "https://".len())
        || (lower.starts_with("mailto:") && trimmed.len() > "mailto:".len())
        || (lower.starts_with("tg://") && trimmed.len() > "tg://".len())
}

fn is_fence_open(line: &str) -> Option<(char, usize, &str)> {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading >= 4 || line.starts_with('\t') {
        return None;
    }
    let stripped = &line[leading..];
    let backticks = stripped.bytes().take_while(|&b| b == b'`').count();
    if backticks >= 3 {
        let info = stripped[backticks..].trim();
        if !info.contains('`') {
            return Some(('`', backticks, info));
        }
    }
    let tildes = stripped.bytes().take_while(|&b| b == b'~').count();
    if tildes >= 3 {
        let info = stripped[tildes..].trim();
        return Some(('~', tildes, info));
    }
    None
}

fn is_fence_close(line: &str, fence_char: char, min_len: usize) -> bool {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading >= 4 || line.starts_with('\t') {
        return false;
    }
    let stripped = &line[leading..];
    let count = stripped.chars().take_while(|&c| c == fence_char).count();
    count >= min_len
        && stripped[count * fence_char.len_utf8()..]
            .trim_matches([' ', '\t', '\r'])
            .is_empty()
}

fn is_horizontal_rule(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return false;
    }
    for marker in ['-', '*', '_'] {
        let mut count = 0usize;
        let mut ok = true;
        for ch in trimmed.chars() {
            if ch == marker {
                count += 1;
            } else if ch != ' ' && ch != '\t' {
                ok = false;
                break;
            }
        }
        if ok && count >= 3 {
            return true;
        }
    }
    false
}

fn parse_atx_heading(line: &str) -> Option<&str> {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading >= 4 {
        return None;
    }
    let stripped = &line[leading..];
    let hashes = stripped.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hashes) {
        return None;
    }
    let after = &stripped[hashes..];
    if after.is_empty() {
        return Some("");
    }
    if !after.starts_with([' ', '\t']) {
        return None;
    }
    let trimmed = after.trim();
    let cleaned = trimmed
        .trim_end_matches('#')
        .trim_end_matches([' ', '\t']);
    let final_heading = if cleaned.is_empty() && !trimmed.chars().all(|c| c == '#') {
        trimmed
    } else {
        cleaned
    };
    Some(final_heading)
}

fn parse_blockquote_line(line: &str) -> Option<&str> {
    let leading = line.bytes().take_while(|&b| b == b' ').count();
    if leading >= 4 {
        return None;
    }
    let stripped = &line[leading..];
    let after = stripped.strip_prefix('>')?;
    Some(after.strip_prefix(' ').unwrap_or(after))
}

fn is_table_row(line: &str) -> bool {
    let trimmed = line.trim();
    trimmed.contains('|') && !trimmed.is_empty()
}

fn is_table_delimiter_row(line: &str) -> bool {
    let trimmed = line.trim();
    if !trimmed.contains('|') || !trimmed.contains('-') {
        return false;
    }
    let inner = trimmed.strip_prefix('|').unwrap_or(trimmed);
    let inner = inner.strip_suffix('|').unwrap_or(inner);
    let mut cols = 0usize;
    for cell in inner.split('|') {
        let c = cell.trim();
        if c.is_empty() {
            return false;
        }
        let core = c.strip_prefix(':').unwrap_or(c);
        let core = core.strip_suffix(':').unwrap_or(core);
        if core.len() < 3 || !core.bytes().all(|b| b == b'-') {
            return false;
        }
        cols += 1;
    }
    cols >= 1
}

fn transform_list_prefix(line: &str) -> Option<(String, &str)> {
    let indent_bytes = line.bytes().take_while(|&b| b == b' ').count();
    let indent = &line[..indent_bytes];
    let rest = &line[indent_bytes..];

    for marker in ["- ", "* ", "+ "] {
        if let Some(after) = rest.strip_prefix(marker) {
            if let Some(task) = after.strip_prefix("[ ] ") {
                return Some((format!("{indent}☐ "), task));
            }
            if let Some(task) = after
                .strip_prefix("[x] ")
                .or_else(|| after.strip_prefix("[X] "))
            {
                return Some((format!("{indent}☑ "), task));
            }
            return Some((format!("{indent}• "), after));
        }
    }

    let digits = rest.bytes().take_while(|b| b.is_ascii_digit()).count();
    if (1..=4).contains(&digits) {
        let after_digits = &rest[digits..];
        if let Some(after) = after_digits
            .strip_prefix(". ")
            .or_else(|| after_digits.strip_prefix(") "))
        {
            let num = &rest[..digits];
            return Some((format!("{indent}{num}. "), after));
        }
    }
    None
}

/// Converts CommonMark/GFM Markdown into Telegram-compatible `HTML` (`parse_mode = "HTML"`).
pub fn markdown_to_telegram_html(markdown: &str) -> String {
    if markdown.is_empty() {
        return String::new();
    }
    let normalized = markdown.replace("\r\n", "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    let mut out_lines: Vec<String> = Vec::with_capacity(lines.len());
    let mut idx = 0usize;

    while idx < lines.len() {
        let line = lines[idx];

        // 1. Fenced code block (``` or ~~~)
        if let Some((fence_char, fence_len, info)) = is_fence_open(line) {
            let lang = sanitize_code_lang(info);
            idx += 1;
            let mut code_lines = Vec::new();
            while idx < lines.len() && !is_fence_close(lines[idx], fence_char, fence_len) {
                code_lines.push(lines[idx]);
                idx += 1;
            }
            if idx < lines.len() {
                idx += 1; // skip closing fence
            }
            let escaped = escape_html_text(&code_lines.join("\n"));
            let block = match lang {
                Some(l) => format!(
                    "<pre><code class=\"language-{}\">{escaped}</code></pre>",
                    escape_html_attr(l)
                ),
                None => format!("<pre>{escaped}</pre>"),
            };
            out_lines.push(block);
            continue;
        }

        // 2. Coalesced blockquote (`> ...`)
        if let Some(first_quote) = parse_blockquote_line(line) {
            let mut quote_lines = vec![render_block_line_inside_quote(first_quote)];
            idx += 1;
            while idx < lines.len() {
                if is_fence_open(lines[idx]).is_some() {
                    break;
                }
                if let Some(q) = parse_blockquote_line(lines[idx]) {
                    quote_lines.push(render_block_line_inside_quote(q));
                    idx += 1;
                } else {
                    break;
                }
            }
            out_lines.push(format!("<blockquote>{}</blockquote>", quote_lines.join("\n")));
            continue;
        }

        // 3. GFM Markdown pipe table -> clean monospace `<pre>` block
        if idx + 1 < lines.len()
            && is_table_row(line)
            && is_table_delimiter_row(lines[idx + 1])
        {
            let mut table_lines = vec![line, lines[idx + 1]];
            idx += 2;
            while idx < lines.len()
                && is_table_row(lines[idx])
                && is_fence_open(lines[idx]).is_none()
            {
                table_lines.push(lines[idx]);
                idx += 1;
            }
            out_lines.push(format!(
                "<pre>{}</pre>",
                escape_html_text(&table_lines.join("\n"))
            ));
            continue;
        }

        // 4. ATX heading (`#`..`######`)
        if let Some(heading) = parse_atx_heading(line) {
            let inner = render_inline_with_active(heading, ActiveInline { bold: true, ..Default::default() });
            if inner.is_empty() {
                out_lines.push(String::new());
            } else {
                out_lines.push(format!("<b>{inner}</b>"));
            }
            idx += 1;
            continue;
        }

        // 5. Horizontal rule
        if is_horizontal_rule(line) {
            out_lines.push("──────────".to_string());
            idx += 1;
            continue;
        }

        // 6. List item (`- `, `* `, `+ `, `- [ ] `, `1. `)
        if let Some((prefix, body)) = transform_list_prefix(line) {
            out_lines.push(format!("{prefix}{}", render_inline(body)));
            idx += 1;
            continue;
        }

        // 7. Regular paragraph / empty line
        out_lines.push(render_inline(line));
        idx += 1;
    }

    out_lines.join("\n")
}

fn render_block_line_inside_quote(line: &str) -> String {
    if let Some(heading) = parse_atx_heading(line) {
        let inner =
            render_inline_with_active(heading, ActiveInline { bold: true, ..Default::default() });
        return if inner.is_empty() {
            String::new()
        } else {
            format!("<b>{inner}</b>")
        };
    }
    if let Some((prefix, body)) = transform_list_prefix(line) {
        return format!("{prefix}{}", render_inline(body));
    }
    render_inline(line)
}

#[derive(Debug, Clone, Copy, Default)]
struct ActiveInline {
    bold: bool,
    italic: bool,
    strike: bool,
    spoiler: bool,
    in_link: bool,
}

fn render_inline(text: &str) -> String {
    render_inline_with_active(text, ActiveInline::default())
}

fn is_escapable_markdown_punct(ch: char) -> bool {
    matches!(
        ch,
        '\\' | '`'
            | '*'
            | '_'
            | '{'
            | '}'
            | '['
            | ']'
            | '('
            | ')'
            | '#'
            | '+'
            | '-'
            | '.'
            | '!'
            | '~'
            | '|'
            | '<'
            | '>'
            | '&'
    )
}

fn prev_char_before(s: &str, byte_idx: usize) -> Option<char> {
    s[..byte_idx].chars().next_back()
}

fn next_char_after(s: &str, byte_idx: usize) -> Option<char> {
    s[byte_idx..].chars().next()
}

fn has_ident_or_path_before(s: &str, byte_idx: usize) -> bool {
    prev_char_before(s, byte_idx)
        .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '/' | '.' | '#' | '@'))
}

fn has_ident_or_path_after(s: &str, byte_idx: usize) -> bool {
    let Some(c) = next_char_after(s, byte_idx) else {
        return false;
    };
    if c.is_ascii_alphanumeric() || matches!(c, '_' | '/') {
        return true;
    }
    if c == '.' {
        return next_char_after(s, byte_idx + 1)
            .is_some_and(|n| n.is_ascii_alphanumeric() || n == '_');
    }
    false
}

fn scan_bare_http_url(rest: &str) -> Option<&str> {
    let lower_prefix = rest.get(..8).map(str::to_ascii_lowercase);
    let is_http = lower_prefix.as_deref() == Some("https://")
        || rest
            .get(..7)
            .is_some_and(|p| p.eq_ignore_ascii_case("http://"));
    if !is_http {
        return None;
    }
    let mut end = 0usize;
    let mut open_parens = 0usize;
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '`') {
            break;
        }
        if ch == '(' {
            open_parens += 1;
        } else if ch == ')' {
            if open_parens == 0 {
                break;
            }
            open_parens -= 1;
        }
        end = idx + ch.len_utf8();
    }
    let mut candidate = &rest[..end];
    while let Some(last) = candidate.chars().next_back() {
        if matches!(last, '.' | ',' | ';' | ':' | '!' | '?' | '\'' | ']') {
            candidate = &candidate[..candidate.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    (candidate.len() > "https://".len()).then_some(candidate)
}

fn render_inline_with_active(s: &str, active: ActiveInline) -> String {
    let mut out = String::with_capacity(s.len());
    let bytes = s.as_bytes();
    let mut i = 0usize;

    while i < s.len() {
        let rest = &s[i..];
        let ch = rest.chars().next().unwrap();

        // 1. Backslash escape `\*`, `\_`, `` \` ``, etc.
        if ch == '\\'
            && let Some(escaped) = s[i + 1..].chars().next()
            && is_escapable_markdown_punct(escaped)
        {
            match escaped {
                '&' => out.push_str("&amp;"),
                '<' => out.push_str("&lt;"),
                '>' => out.push_str("&gt;"),
                other => out.push(other),
            }
            i += 1 + escaped.len_utf8();
            continue;
        }

        // 2. Inline code span `` `...` `` (supports multi-backtick spans)
        if ch == '`' {
            let ticks = rest.bytes().take_while(|&b| b == b'`').count();
            let after_open = i + ticks;
            if let Some((content_end, close_end)) = find_closing_backticks(s, after_open, ticks) {
                let raw_code = &s[after_open..content_end];
                let normalized_code = if raw_code.len() >= 2
                    && raw_code.starts_with(' ')
                    && raw_code.ends_with(' ')
                    && raw_code.bytes().any(|b| b != b' ')
                {
                    &raw_code[1..raw_code.len() - 1]
                } else {
                    raw_code
                };
                out.push_str("<code>");
                out.push_str(&escape_html_text(normalized_code));
                out.push_str("</code>");
                i = close_end;
                continue;
            } else {
                // Unmatched backtick run: emit literally so we don't re-enter at `i + 1`
                out.push_str(&rest[..ticks]);
                i = after_open;
                continue;
            }
        }

        // 2b. Angle-bracket autolink `<https://...>` / `<mailto:...>`
        if ch == '<'
            && !active.in_link
            && let Some(rel_gt) = rest[1..].find('>')
        {
            let inner = &rest[1..1 + rel_gt];
            if !inner.contains('<') && is_safe_link_url(inner) {
                out.push_str("<a href=\"");
                out.push_str(&escape_html_attr(inner));
                out.push_str("\">");
                out.push_str(&escape_html_text(inner));
                out.push_str("</a>");
                i += 2 + rel_gt;
                continue;
            }
        }

        // 2c. Bare `http://` or `https://` URL: emit escaped text atomically so `_`, `*`, `~`
        // inside URLs (`https://example.com/_next/chunk_1_.js`) are never mangled into emphasis!
        if !active.in_link
            && matches!(ch, 'h' | 'H')
            && !prev_char_before(s, i).is_some_and(|c| c.is_ascii_alphanumeric())
            && let Some(bare_url) = scan_bare_http_url(rest)
        {
            out.push_str(&escape_html_text(bare_url));
            i += bare_url.len();
            continue;
        }

        // 3. Markdown link `[label](url)` (disallow nested links)
        if ch == '['
            && !active.in_link
            && let Some((label, url, end_idx)) = try_parse_link(s, i)
        {
            if is_safe_link_url(url) {
                let rendered_label = render_inline_with_active(
                    label,
                    ActiveInline {
                        in_link: true,
                        ..active
                    },
                );
                let safe_label = if rendered_label.is_empty() {
                    escape_html_text(url.trim())
                } else {
                    rendered_label
                };
                out.push_str("<a href=\"");
                out.push_str(&escape_html_attr(url.trim()));
                out.push_str("\">");
                out.push_str(&safe_label);
                out.push_str("</a>");
                i = end_idx;
                continue;
            }
            let lower_url = url.trim().to_ascii_lowercase();
            if lower_url.starts_with("javascript:")
                || lower_url.starts_with("vbscript:")
                || lower_url.starts_with("data:")
            {
                let rendered_label = render_inline_with_active(
                    label,
                    ActiveInline {
                        in_link: true,
                        ..active
                    },
                );
                out.push_str(&rendered_label);
                i = end_idx;
                continue;
            }
        }

        // 4. Bold + Italic `***...***`
        if !active.bold
            && !active.italic
            && rest.starts_with("***")
            && next_char_after(s, i + 3).is_some_and(|c| !c.is_whitespace() && c != '*')
            && let Some(close_pos) = find_closing_delim(s, i + 3, "***", false)
        {
            let inner = render_inline_with_active(
                &s[i + 3..close_pos],
                ActiveInline {
                    bold: true,
                    italic: true,
                    ..active
                },
            );
            out.push_str("<b><i>");
            out.push_str(&inner);
            out.push_str("</i></b>");
            i = close_pos + 3;
            continue;
        }

        // 5. Bold `**...**`
        if !active.bold
            && rest.starts_with("**")
            && !rest.starts_with("***")
            && next_char_after(s, i + 2).is_some_and(|c| !c.is_whitespace())
            && let Some(close_pos) = find_closing_delim(s, i + 2, "**", false)
        {
            let inner = render_inline_with_active(
                &s[i + 2..close_pos],
                ActiveInline {
                    bold: true,
                    ..active
                },
            );
            out.push_str("<b>");
            out.push_str(&inner);
            out.push_str("</b>");
            i = close_pos + 2;
            continue;
        }

        // 6a. Python/C ASCII dunder identifier `__init__`, `__init__.py`, `__repr__`, `__x86_64__`:
        //     consume the entire `__<ascii_ident>__` token atomically so two dunders on the same line
        //     never pair across each other into `<b>init__.py ... __repr</b>`!
        if rest.starts_with("__")
            && !rest.starts_with("___")
            && let Some(rel_close) = rest[2..].find("__")
            && rel_close > 0
            && rest[2..2 + rel_close]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !rest[2 + rel_close..].starts_with("___")
        {
            let total = 4 + rel_close;
            out.push_str(&rest[..total]);
            i += total;
            continue;
        }

        // 6b. Bold `__...__` (phrases or non-ASCII text like `__very important__` / `__中文加粗__`)
        if !active.bold
            && rest.starts_with("__")
            && !rest.starts_with("___")
            && !has_ident_or_path_before(s, i)
            && next_char_after(s, i + 2).is_some_and(|c| !c.is_whitespace() && c != '_')
            && let Some(close_pos) = find_closing_delim(s, i + 2, "__", true)
        {
            let raw_inner = &s[i + 2..close_pos];
            let inner = render_inline_with_active(
                raw_inner,
                ActiveInline {
                    bold: true,
                    ..active
                },
            );
            out.push_str("<b>");
            out.push_str(&inner);
            out.push_str("</b>");
            i = close_pos + 2;
            continue;
        }

        // 7. Strikethrough `~~...~~`
        if !active.strike
            && rest.starts_with("~~")
            && !rest.starts_with("~~~")
            && next_char_after(s, i + 2).is_some_and(|c| !c.is_whitespace() && c != '~')
            && let Some(close_pos) = find_closing_delim(s, i + 2, "~~", false)
        {
            let inner = render_inline_with_active(
                &s[i + 2..close_pos],
                ActiveInline {
                    strike: true,
                    ..active
                },
            );
            out.push_str("<s>");
            out.push_str(&inner);
            out.push_str("</s>");
            i = close_pos + 2;
            continue;
        }

        // 8. Spoiler `||...||`
        if !active.spoiler
            && rest.starts_with("||")
            && !rest.starts_with("|||")
            && next_char_after(s, i + 2).is_some_and(|c| !c.is_whitespace() && c != '|')
            && let Some(close_pos) = find_closing_delim(s, i + 2, "||", false)
        {
            let inner = render_inline_with_active(
                &s[i + 2..close_pos],
                ActiveInline {
                    spoiler: true,
                    ..active
                },
            );
            out.push_str("<tg-spoiler>");
            out.push_str(&inner);
            out.push_str("</tg-spoiler>");
            i = close_pos + 2;
            continue;
        }

        // 9. Italic `*...*`
        if !active.italic
            && bytes[i] == b'*'
            && !rest.starts_with("**")
            && next_char_after(s, i + 1).is_some_and(|c| !c.is_whitespace() && c != '*')
            && let Some(close_pos) = find_closing_single_star(s, i + 1)
        {
            let inner = render_inline_with_active(
                &s[i + 1..close_pos],
                ActiveInline {
                    italic: true,
                    ..active
                },
            );
            out.push_str("<i>");
            out.push_str(&inner);
            out.push_str("</i>");
            i = close_pos + 1;
            continue;
        }

        // 10a. Relative path token starting with `_` (e.g. `_next/static_`, `_cache_/app.log`, `_foo_.py`):
        //      consume the non-whitespace path token atomically so underscores across path segments never pair!
        if bytes[i] == b'_' && !rest.starts_with("__") {
            let seg_len = rest[1..]
                .bytes()
                .take_while(|b| b.is_ascii_alphanumeric())
                .count();
            let is_path_token = seg_len > 0
                && (rest.as_bytes().get(1 + seg_len) == Some(&b'/')
                    || (rest.as_bytes().get(1 + seg_len) == Some(&b'_')
                        && rest.as_bytes().get(2 + seg_len) != Some(&b'_')
                        && has_ident_or_path_after(s, i + 2 + seg_len)));
            if is_path_token {
                let mut token_len = 0usize;
                for (idx, c) in rest.char_indices() {
                    if c.is_whitespace() || matches!(c, '<' | '>' | '`' | '，' | '。' | '；' | '！' | '？') {
                        break;
                    }
                    token_len = idx + c.len_utf8();
                }
                out.push_str(&escape_html_text(&rest[..token_len]));
                i += token_len;
                continue;
            }
        }

        // 10b. Italic `_..._` (strict word/path boundary so `snake_case_name`, `/_next/`, and URLs are never mangled)
        if !active.italic
            && bytes[i] == b'_'
            && !rest.starts_with("__")
            && !has_ident_or_path_before(s, i)
            && next_char_after(s, i + 1).is_some_and(|c| !c.is_whitespace() && c != '_')
            && let Some(close_pos) = find_closing_single_underscore(s, i + 1)
        {
            let inner = render_inline_with_active(
                &s[i + 1..close_pos],
                ActiveInline {
                    italic: true,
                    ..active
                },
            );
            out.push_str("<i>");
            out.push_str(&inner);
            out.push_str("</i>");
            i = close_pos + 1;
            continue;
        }

        // Plain character (HTML-escaped)
        match ch {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            other => out.push(other),
        }
        i += ch.len_utf8();
    }

    out
}

fn find_closing_backticks(s: &str, mut idx: usize, ticks: usize) -> Option<(usize, usize)> {
    let bytes = s.as_bytes();
    while idx < bytes.len() {
        if bytes[idx] == b'`' {
            let run = bytes[idx..].iter().take_while(|&&b| b == b'`').count();
            if run == ticks {
                return Some((idx, idx + run));
            }
            idx += run;
        } else {
            idx += 1;
        }
    }
    None
}

fn skip_inline_code_if_at_backtick(s: &str, idx: usize) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.get(idx) != Some(&b'`') {
        return None;
    }
    let ticks = bytes[idx..].iter().take_while(|&&b| b == b'`').count();
    if let Some((_, close_end)) = find_closing_backticks(s, idx + ticks, ticks) {
        Some(close_end)
    } else {
        Some(idx + ticks)
    }
}

fn find_closing_delim(
    s: &str,
    start: usize,
    delim: &str,
    require_word_boundary_after: bool,
) -> Option<usize> {
    let mut unclosed_single_star = false;
    let mut i = start;
    while i < s.len() {
        let ch = s[i..].chars().next().unwrap();
        if ch == '\\' {
            i += 1;
            if let Some(next) = s.get(i..).and_then(|r| r.chars().next()) {
                i += next.len_utf8();
            }
            continue;
        }
        if let Some(after_code) = skip_inline_code_if_at_backtick(s, i) {
            i = after_code;
            continue;
        }
        if delim == "**" && ch == '*' && !s[i..].starts_with("**") {
            if !unclosed_single_star {
                if next_char_after(s, i + 1).is_some_and(|c| !c.is_whitespace() && c != '*') {
                    unclosed_single_star = true;
                }
            } else if prev_char_before(s, i).is_some_and(|c| !c.is_whitespace()) {
                unclosed_single_star = false;
            }
            i += 1;
            continue;
        }
        if delim == "**"
            && unclosed_single_star
            && s[i..].starts_with("***")
            && !s[i..].starts_with("****")
            && i > start
            && prev_char_before(s, i).is_some_and(|c| !c.is_whitespace())
        {
            // First `*` closes the inner `*italic*`, remaining `**` at `i + 1` closes outer `**bold**`!
            return Some(i + 1);
        }
        if s[i..].starts_with(delim) {
            let prev_ok = i > start && prev_char_before(s, i).is_some_and(|c| !c.is_whitespace());
            let after_idx = i + delim.len();
            let boundary_ok =
                !require_word_boundary_after || !has_ident_or_path_after(s, after_idx);
            if prev_ok && boundary_ok {
                return Some(i);
            }
        }
        i += ch.len_utf8();
    }
    None
}

fn find_closing_single_star(s: &str, start: usize) -> Option<usize> {
    let mut i = start;
    while i < s.len() {
        let ch = s[i..].chars().next().unwrap();
        if ch == '\\' {
            i += 1;
            if let Some(next) = s.get(i..).and_then(|r| r.chars().next()) {
                i += next.len_utf8();
            }
            continue;
        }
        if let Some(after_code) = skip_inline_code_if_at_backtick(s, i) {
            i = after_code;
            continue;
        }
        // Skip `**...**` inside `*...*` so `*italic **bold** italic*` pairs properly!
        if s[i..].starts_with("**") {
            if let Some(bold_close) = find_closing_delim(s, i + 2, "**", false) {
                i = bold_close + 2;
                continue;
            }
            let run = s[i..].bytes().take_while(|&b| b == b'*').count();
            i += run;
            continue;
        }
        if ch == '*' && i > start && prev_char_before(s, i).is_some_and(|c| !c.is_whitespace()) {
            return Some(i);
        }
        i += ch.len_utf8();
    }
    None
}

fn find_closing_single_underscore(s: &str, start: usize) -> Option<usize> {
    let mut i = start;
    while i < s.len() {
        let ch = s[i..].chars().next().unwrap();
        if ch == '\\' {
            i += 1;
            if let Some(next) = s.get(i..).and_then(|r| r.chars().next()) {
                i += next.len_utf8();
            }
            continue;
        }
        if let Some(after_code) = skip_inline_code_if_at_backtick(s, i) {
            i = after_code;
            continue;
        }
        if s[i..].starts_with("__") {
            let run = s[i..].bytes().take_while(|&b| b == b'_').count();
            i += run;
            continue;
        }
        if ch == '_'
            && i > start
            && prev_char_before(s, i).is_some_and(|c| !c.is_whitespace() && c != '_')
            && !has_ident_or_path_after(s, i + 1)
        {
            return Some(i);
        }
        i += ch.len_utf8();
    }
    None
}

fn try_parse_link(s: &str, start: usize) -> Option<(&str, &str, usize)> {
    debug_assert_eq!(s.as_bytes()[start], b'[');
    let mut i = start + 1;
    let mut bracket_depth = 1usize;
    let mut close_bracket = None;

    while i < s.len() {
        let ch = s[i..].chars().next().unwrap();
        if ch == '\\' {
            i += 1;
            if let Some(next) = s.get(i..).and_then(|r| r.chars().next()) {
                i += next.len_utf8();
            }
            continue;
        }
        if let Some(after_code) = skip_inline_code_if_at_backtick(s, i) {
            i = after_code;
            continue;
        }
        if ch == '[' {
            bracket_depth += 1;
        } else if ch == ']' {
            bracket_depth -= 1;
            if bracket_depth == 0 {
                close_bracket = Some(i);
                break;
            }
        }
        i += ch.len_utf8();
    }

    let close_bracket = close_bracket?;
    if s.as_bytes().get(close_bracket + 1) != Some(&b'(') {
        return None;
    }

    let url_start = close_bracket + 2;
    let mut j = url_start;
    let mut paren_depth = 1usize;
    while j < s.len() {
        let ch = s[j..].chars().next().unwrap();
        if ch == '\\' {
            j += 1;
            if let Some(next) = s.get(j..).and_then(|r| r.chars().next()) {
                j += next.len_utf8();
            }
            continue;
        }
        if ch == '(' {
            paren_depth += 1;
        } else if ch == ')' {
            paren_depth -= 1;
            if paren_depth == 0 {
                let label = &s[start + 1..close_bracket];
                let raw_target = s[url_start..j].trim();
                // Support optional `<url>` or `url "title"`
                let url = if let Some(inner) = raw_target
                    .strip_prefix('<')
                    .and_then(|r| r.strip_suffix('>'))
                {
                    inner
                } else {
                    raw_target.split_whitespace().next().unwrap_or("")
                };
                return Some((label, url, j + 1));
            }
        }
        j += ch.len_utf8();
    }
    None
}

// ============================================================================
// HTML-TAG-BALANCED 4096-CHARACTER SPLITTER
// ============================================================================

#[derive(Debug, Clone)]
enum HtmlToken<'a> {
    OpenTag {
        raw: &'a str,
        tag: OpenTag,
    },
    CloseTag {
        raw: &'a str,
        name: &'a str,
    },
    Entity(&'a str),
    Grapheme(&'a str),
}

fn parse_known_tag(tag_inner: &str) -> Option<Result<OpenTag, &str>> {
    if let Some(close_name) = tag_inner.strip_prefix('/') {
        let close_name = close_name.trim();
        return matches!(
            close_name,
            "b" | "i" | "u" | "s" | "tg-spoiler" | "code" | "pre" | "blockquote" | "a"
        )
        .then_some(Err(close_name));
    }
    let name = tag_inner
        .split_whitespace()
        .next()
        .unwrap_or("")
        .trim();
    let close_name = match name {
        "b" => "b",
        "i" => "i",
        "u" => "u",
        "s" => "s",
        "tg-spoiler" => "tg-spoiler",
        "code" => "code",
        "pre" => "pre",
        "blockquote" => "blockquote",
        "a" => "a",
        _ => return None,
    };
    Some(Ok(OpenTag {
        close_name,
        open_markup: format!("<{tag_inner}>"),
    }))
}

fn tokenize_html(html: &str) -> Vec<HtmlToken<'_>> {
    let mut tokens = Vec::new();
    let mut i = 0usize;
    let bytes = html.as_bytes();
    while i < html.len() {
        if bytes[i] == b'<'
            && let Some(rel_end) = html[i..].find('>')
        {
            let end = i + rel_end + 1;
            let raw = &html[i..end];
            let inner = &html[i + 1..end - 1];
            if let Some(parsed) = parse_known_tag(inner) {
                match parsed {
                    Ok(tag) => tokens.push(HtmlToken::OpenTag { raw, tag }),
                    Err(name) => tokens.push(HtmlToken::CloseTag { raw, name }),
                }
                i = end;
                continue;
            }
        }
        if bytes[i] == b'&'
            && let Some(rel_semi) = html[i..].find(';')
            && (2..=11).contains(&rel_semi)
            && html[i + 1..i + rel_semi]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'#')
        {
            let end = i + rel_semi + 1;
            tokens.push(HtmlToken::Entity(&html[i..end]));
            i = end;
            continue;
        }
        // Tokenize extended grapheme clusters atomically (stopping before `<` or `&` so tags and
        // entities are never swallowed into a preceding cluster).
        let cluster_end = crate::reliability::utf8::next_grapheme_cluster_end(html, i);
        let safe_end = html[i..cluster_end]
            .char_indices()
            .skip(1)
            .find(|&(_, c)| matches!(c, '<' | '&'))
            .map_or(cluster_end, |(rel, _)| i + rel);
        tokens.push(HtmlToken::Grapheme(&html[i..safe_end]));
        i = safe_end;
    }
    tokens
}

fn closing_chars_len(stack: &[OpenTag]) -> usize {
    stack.iter().map(|t| t.close_name.len() + 3).sum()
}

fn decode_numeric_entity(ent: &str) -> Option<char> {
    let body = ent.strip_prefix("&#")?.strip_suffix(';')?;
    let code = if let Some(hex) = body.strip_prefix('x').or_else(|| body.strip_prefix('X')) {
        u32::from_str_radix(hex, 16).ok()?
    } else {
        body.parse::<u32>().ok()?
    };
    char::from_u32(code).filter(|c| !c.is_control() || matches!(c, '\n' | '\t'))
}

/// Maximum character length of a single atomic HTML entity / ZWJ grapheme cluster token.
const MAX_ATOMIC_ENTITY_CHARS: usize = 12;

/// Splits a Telegram HTML string into chunks whose Unicode scalar (`char`) length (matching
/// Telegram Bot API's 4096-character limit, including all balancing closing/reopening tags) is
/// strictly `<= char_limit`, never splitting inside an HTML tag, `&...;` entity, or multi-codepoint
/// emoji ZWJ / flag / combining grapheme cluster, preferring paragraph/line/CJK-sentence/space
/// breakpoints, and automatically closing & reopening active tags across splits.
pub fn split_telegram_html_parts(html: &str, char_limit: usize) -> Vec<String> {
    if html.is_empty() {
        return Vec::new();
    }
    let char_limit = char_limit.max(MAX_ATOMIC_ENTITY_CHARS);
    if html.chars().count() <= char_limit {
        return vec![html.to_owned()];
    }

    let tokens = tokenize_html(html);
    let mut parts = Vec::new();
    let mut idx = 0usize;
    let mut active_stack: Vec<OpenTag> = Vec::new();

    while idx < tokens.len() {
        let mut buf = String::new();
        let mut char_count = 0usize;
        // Only reopen tags from `active_stack` that still leave at least `MAX_ATOMIC_ENTITY_CHARS`
        // chars of room for the first content token (including an `&...;` entity / ZWJ emoji) + close tags.
        let mut reopened_stack = Vec::with_capacity(active_stack.len());
        for tag in &active_stack {
            let open_c = tag.open_markup.chars().count();
            let close_c = closing_chars_len(&reopened_stack) + tag.close_name.len() + 3;
            if char_count + open_c + close_c + MAX_ATOMIC_ENTITY_CHARS <= char_limit {
                buf.push_str(&tag.open_markup);
                char_count += open_c;
                reopened_stack.push(tag.clone());
            }
        }
        active_stack = reopened_stack;

        let mut stack = active_stack.clone();
        // Checkpoints: `(next_idx, buf_byte_len, stack_snapshot)`
        let mut last_para_break: Option<(usize, usize, Vec<OpenTag>)> = None;
        let mut last_line_break: Option<(usize, usize, Vec<OpenTag>)> = None;
        let mut last_cjk_sentence_break: Option<(usize, usize, Vec<OpenTag>)> = None;
        let mut last_space_break: Option<(usize, usize, Vec<OpenTag>)> = None;
        let mut last_cjk_clause_break: Option<(usize, usize, Vec<OpenTag>)> = None;
        let mut before_trailing_open_tags: Option<(usize, usize, Vec<OpenTag>)> = None;
        let mut made_progress = false;
        let mut prev_was_newline = false;

        while idx < tokens.len() {
            let tok_chars = match &tokens[idx] {
                HtmlToken::OpenTag { raw, .. } => raw.chars().count(),
                HtmlToken::CloseTag { raw, name } => {
                    if let Some(pos) = stack.iter().rposition(|t| t.close_name == *name) {
                        if pos + 1 == stack.len() {
                            raw.chars().count()
                        } else {
                            // Out-of-order close: temporarily close inner tags `(pos+1)..len`,
                            // emit `</name>`, and reopen inner tags to keep strict LIFO HTML nesting.
                            let inner = &stack[pos + 1..];
                            let inner_close: usize =
                                inner.iter().map(|t| t.close_name.len() + 3).sum();
                            let inner_reopen: usize =
                                inner.iter().map(|t| t.open_markup.chars().count()).sum();
                            inner_close + raw.chars().count() + inner_reopen
                        }
                    } else {
                        0
                    }
                }
                HtmlToken::Entity(raw) | HtmlToken::Grapheme(raw) => raw.chars().count(),
            };
            let future_closing = match &tokens[idx] {
                HtmlToken::OpenTag { tag, .. } => {
                    closing_chars_len(&stack) + tag.close_name.len() + 3
                }
                HtmlToken::CloseTag { name, .. } => {
                    if let Some(pos) = stack.iter().rposition(|t| t.close_name == *name) {
                        closing_chars_len(&stack) - (stack[pos].close_name.len() + 3)
                    } else {
                        closing_chars_len(&stack)
                    }
                }
                _ => closing_chars_len(&stack),
            };

            if made_progress && char_count + tok_chars + future_closing > char_limit {
                // Prefer paragraph -> line -> CJK sentence -> space -> CJK clause -> before trailing open tag.
                let chosen = last_para_break
                    .take()
                    .or_else(|| last_line_break.take())
                    .or_else(|| last_cjk_sentence_break.take())
                    .or_else(|| last_space_break.take())
                    .or_else(|| last_cjk_clause_break.take())
                    .or_else(|| before_trailing_open_tags.take());
                let reopen_prefix_bytes: usize =
                    active_stack.iter().map(|t| t.open_markup.len()).sum();
                if let Some((rewind_idx, buf_len, saved_stack)) = chosen
                    && buf_len > reopen_prefix_bytes
                {
                    idx = rewind_idx;
                    buf.truncate(buf_len);
                    stack = saved_stack;
                }
                break;
            }

            match &tokens[idx] {
                HtmlToken::OpenTag { raw, tag } => {
                    if char_count + tok_chars + future_closing + MAX_ATOMIC_ENTITY_CHARS
                        > char_limit
                    {
                        if made_progress {
                            break;
                        }
                        idx += 1;
                        continue;
                    }
                    if made_progress && before_trailing_open_tags.is_none() {
                        before_trailing_open_tags = Some((idx, buf.len(), stack.clone()));
                    }
                    buf.push_str(raw);
                    char_count += tok_chars;
                    stack.push(tag.clone());
                    prev_was_newline = false;
                }
                HtmlToken::CloseTag { raw, name } => {
                    if let Some(pos) = stack.iter().rposition(|t| t.close_name == *name) {
                        if pos + 1 == stack.len() {
                            buf.push_str(raw);
                            char_count += tok_chars;
                            stack.pop();
                        } else if char_count + tok_chars + future_closing <= char_limit {
                            let inner: Vec<OpenTag> = stack.drain(pos + 1..).collect();
                            for t in inner.iter().rev() {
                                buf.push_str(&t.close_markup());
                            }
                            buf.push_str(raw);
                            stack.pop();
                            for t in inner {
                                buf.push_str(&t.open_markup);
                                stack.push(t);
                            }
                            char_count += tok_chars;
                        } else if made_progress {
                            break;
                        } else {
                            stack.remove(pos);
                        }
                    }
                    before_trailing_open_tags = None;
                    prev_was_newline = false;
                }
                HtmlToken::Entity(raw) => {
                    buf.push_str(raw);
                    char_count += tok_chars;
                    made_progress = true;
                    before_trailing_open_tags = None;
                    prev_was_newline = false;
                }
                HtmlToken::Grapheme(raw) => {
                    if !made_progress && char_count + tok_chars + future_closing > char_limit {
                        // Pathological single grapheme cluster exceeding `char_limit` (e.g. >4096
                        // combining marks): emit up to available `char` slots so we always make progress.
                        let avail = char_limit.saturating_sub(char_count + future_closing).max(1);
                        let mut taken = 0usize;
                        for ch in raw.chars().take(avail) {
                            buf.push(ch);
                            taken += 1;
                        }
                        char_count += taken;
                        made_progress = true;
                        let consumed_bytes: usize =
                            raw.chars().take(taken).map(char::len_utf8).sum();
                        if consumed_bytes < raw.len() {
                            // Remaining tail of oversized cluster is dropped cleanly at limit.
                        }
                    } else {
                        buf.push_str(raw);
                        char_count += tok_chars;
                        made_progress = true;
                    }
                    before_trailing_open_tags = None;
                    if *raw == "\n" || *raw == "\r\n" {
                        if prev_was_newline {
                            last_para_break = Some((idx + 1, buf.len(), stack.clone()));
                        } else {
                            last_line_break = Some((idx + 1, buf.len(), stack.clone()));
                        }
                        prev_was_newline = true;
                    } else {
                        if *raw == " " {
                            last_space_break = Some((idx + 1, buf.len(), stack.clone()));
                        } else if let Some(last_ch) = raw.chars().next_back() {
                            if crate::reliability::utf8::is_cjk_sentence_punct(last_ch) {
                                last_cjk_sentence_break = Some((idx + 1, buf.len(), stack.clone()));
                            } else if crate::reliability::utf8::is_cjk_clause_punct(last_ch) {
                                last_cjk_clause_break = Some((idx + 1, buf.len(), stack.clone()));
                            }
                        }
                        prev_was_newline = false;
                    }
                }
            }
            idx += 1;
        }

        for tag in stack.iter().rev() {
            buf.push_str(&tag.close_markup());
        }
        parts.push(buf);
        active_stack = stack;
    }

    parts
}

/// Strips known Telegram HTML tags and unescapes named & numeric HTML entities to produce a clean
/// plain-text fallback if the Telegram Bot API ever rejects an entity payload.
pub fn strip_telegram_html_tags(html: &str) -> String {
    let mut out = String::with_capacity(html.len());
    for tok in tokenize_html(html) {
        match tok {
            HtmlToken::OpenTag { .. } | HtmlToken::CloseTag { .. } => {}
            HtmlToken::Entity(ent) => match ent {
                "&lt;" => out.push('<'),
                "&gt;" => out.push('>'),
                "&amp;" => out.push('&'),
                "&quot;" => out.push('"'),
                "&#39;" | "&apos;" => out.push('\''),
                other => {
                    if let Some(decoded) = decode_numeric_entity(other) {
                        out.push(decoded);
                    } else {
                        out.push_str(other);
                    }
                }
            },
            HtmlToken::Grapheme(raw) => out.push_str(raw),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_common_markdown_constructs_and_escapes_html() {
        let md = "\
# 今日总结 <v0.4>

这里有 **加粗**、*斜体*、_词边界斜体_、~~删除线~~ 和 ||剧透内容||。
注意 `Result<Vec<T>> && a < b` 必须原样转义，且 snake_case `scheduled_cron_tasks` 与裸露的 mcp__github__list_issues 或 foo_bar_baz 绝不能被误拆成斜体/粗体！

- [x] 已完成任务
- [ ] 待办事项 `cargo test`
1. 第一步：访问 [Rust Wiki](https://en.wikipedia.org/wiki/Rust_(programming_language)?a=1&b=2)
2. 恶意链接拦截：[click](javascript:alert(1))

> 引用第一行 **重点**
> 引用第二行 `<tag>`

```rust
fn add(a: i32, b: i32) -> bool {
    a < b && b > 0
}
```

| 阶段 | 状态 |
| --- | --- |
| 0.4 | 进行中 |";

        let html = markdown_to_telegram_html(md);
        assert!(html.contains("<b>今日总结 &lt;v0.4&gt;</b>"), "{html}");
        assert!(html.contains("<b>加粗</b>"), "{html}");
        assert!(html.contains("<i>斜体</i>"), "{html}");
        assert!(html.contains("<i>词边界斜体</i>"), "{html}");
        assert!(html.contains("<s>删除线</s>"), "{html}");
        assert!(html.contains("<tg-spoiler>剧透内容</tg-spoiler>"), "{html}");
        assert!(
            html.contains("<code>Result&lt;Vec&lt;T&gt;&gt; &amp;&amp; a &lt; b</code>"),
            "{html}"
        );
        assert!(html.contains("mcp__github__list_issues"), "{html}");
        assert!(html.contains("foo_bar_baz"), "{html}");
        assert!(html.contains("☑ 已完成任务"), "{html}");
        assert!(html.contains("☐ 待办事项 <code>cargo test</code>"), "{html}");
        assert!(
            html.contains("<a href=\"https://en.wikipedia.org/wiki/Rust_(programming_language)?a=1&amp;b=2\">Rust Wiki</a>"),
            "{html}"
        );
        assert!(!html.contains("href=\"javascript:"), "{html}");
        assert!(
            html.contains("<blockquote>引用第一行 <b>重点</b>\n引用第二行 <code>&lt;tag&gt;</code></blockquote>"),
            "{html}"
        );
        assert!(
            html.contains("<pre><code class=\"language-rust\">fn add(a: i32, b: i32) -&gt; bool {\n    a &lt; b &amp;&amp; b &gt; 0\n}</code></pre>"),
            "{html}"
        );
        assert!(html.contains("<pre>| 阶段 | 状态 |"), "{html}");
    }

    #[test]
    fn splits_long_html_keeping_every_chunk_within_limit_and_tags_balanced() {
        let mut long_code = String::from("说明文字：\n\n```python\n");
        for n in 0..300 {
            long_code.push_str(&format!("if x_{n} < 10 and y_{n} > 20:\n    print(\"line {n} & ok\")\n"));
        }
        long_code.push_str("```\n\n收尾 **完成**！");

        let html = markdown_to_telegram_html(&long_code);
        assert!(html.chars().count() > 4096);
        let chunks = split_telegram_html_parts(&html, 4096);
        assert!(chunks.len() >= 3);
        for (i, chunk) in chunks.iter().enumerate() {
            assert!(
                chunk.chars().count() <= 4096,
                "chunk {i} exceeded 4096 chars: {}",
                chunk.chars().count()
            );
            assert_eq!(
                chunk.matches("<pre>").count(),
                chunk.matches("</pre>").count(),
                "unbalanced <pre> in chunk {i}: {chunk}"
            );
            assert_eq!(
                chunk.matches("<code").count(),
                chunk.matches("</code>").count(),
                "unbalanced <code> in chunk {i}: {chunk}"
            );
            assert_eq!(
                chunk.matches("<b>").count(),
                chunk.matches("</b>").count(),
                "unbalanced <b> in chunk {i}: {chunk}"
            );
        }
        assert!(chunks.last().unwrap().contains("<b>完成</b>"));
    }

    #[test]
    fn preserves_dunders_bare_urls_paths_autolinks_nested_bold_italic_and_oversized_url_splits() {
        let md = "\
检查 __init__.py 与 __repr__ 方法，路径 /var/tmp/_cache_/app.log 与 _next/static_，\
裸链 https://example.com/_next/chunk_1_.js?x=1&y=2 与自动链接 <https://example.com/auto?a=1&b=2>，\
嵌套强调 **注意：*极其关键***，以及 __带空格短语加粗__ 和 __中文双下划线__！";
        let html = markdown_to_telegram_html(md);
        assert!(html.contains("__init__.py"), "dunder mangled: {html}");
        assert!(html.contains("__repr__"), "dunder mangled: {html}");
        assert!(html.contains("/var/tmp/_cache_/app.log"), "path mangled: {html}");
        assert!(html.contains("_next/static_"), "leading path segment mangled: {html}");
        assert!(
            html.contains("https://example.com/_next/chunk_1_.js?x=1&amp;y=2"),
            "bare URL underscores mangled: {html}"
        );
        assert!(
            html.contains("<a href=\"https://example.com/auto?a=1&amp;b=2\">https://example.com/auto?a=1&amp;b=2</a>"),
            "autolink missing: {html}"
        );
        assert!(
            html.contains("<b>注意：<i>极其关键</i></b>"),
            "nested bold+italic broken: {html}"
        );
        assert!(html.contains("<b>带空格短语加粗</b>"), "{html}");
        assert!(html.contains("<b>中文双下划线</b>"), "{html}");

        // 4,100 emojis wrapped in bold splits cleanly at 4096-char boundary without splitting surrogate/UTF-8 bytes
        let emoji_md = format!("**{}**", "🚀".repeat(4100));
        let emoji_html = markdown_to_telegram_html(&emoji_md);
        let emoji_chunks = split_telegram_html_parts(&emoji_html, 4096);
        assert_eq!(emoji_chunks.len(), 2);
        for (idx, chunk) in emoji_chunks.iter().enumerate() {
            assert!(
                chunk.chars().count() <= 4096,
                "emoji chunk {idx} exceeded 4096 chars: {}",
                chunk.chars().count()
            );
            assert_eq!(chunk.matches("<b>").count(), 1);
            assert_eq!(chunk.matches("</b>").count(), 1);
        }

        // Oversized URL (> 2048 chars) must not blow up into >4096 per-character `<a href>` chunks
        let huge_url_md = format!("[click](https://example.com/{})", "a".repeat(4200));
        let huge_url_html = markdown_to_telegram_html(&huge_url_md);
        let huge_url_chunks = split_telegram_html_parts(&huge_url_html, 4096);
        assert_eq!(huge_url_chunks.len(), 2);
        for chunk in &huge_url_chunks {
            assert!(chunk.chars().count() <= 4096);
        }

        // Adversarial small char_limit with oversized open tag wrapper drops the wrapper instead of exceeding limit
        let tight_chunks =
            split_telegram_html_parts("<pre><code class=\"language-typescript\">hello world</code></pre>", 24);
        for chunk in &tight_chunks {
            assert!(chunk.chars().count() <= 24, "chunk exceeded 24: {chunk}");
        }

        // Near-limit `<a href="...">` (4090 chars + 4 chars `</a>` = 4094 chars) immediately followed
        // by `&amp;` (5 chars) or `&quot;` (6 chars) MUST NOT overflow 4096 chars!
        let near_limit_entity_html = format!(
            "<a href=\"https://example.com/{}\">&amp;ok &quot;tail&quot;</a>",
            "a".repeat(4059)
        );
        let entity_chunks = split_telegram_html_parts(&near_limit_entity_html, 4096);
        assert!(!entity_chunks.is_empty());
        for (idx, chunk) in entity_chunks.iter().enumerate() {
            assert!(
                chunk.chars().count() <= 4096,
                "near-limit entity chunk {idx} exceeded 4096 chars: {}",
                chunk.chars().count()
            );
        }

        // Escaped angle brackets & ampersand (`\<tag\> \&`) drop markdown backslash cleanly
        assert_eq!(markdown_to_telegram_html("\\<tag\\> \\&"), "&lt;tag&gt; &amp;");
    }

    #[test]
    fn preserves_zwj_families_flags_cjk_sentences_numeric_entities_and_repairs_interleaved_tags() {
        // ZWJ family (`👨‍👩‍👧‍👦`, 7 chars) + flag pair (`🇺🇸`, 2 chars) inside bold CJK sentences
        let cjk_zwj = format!(
            "<b>第一段说明👨‍👩‍👧‍👦🇺🇸已完成。{}收尾确认！</b>",
            "核心链路稳定运行👨‍👩‍👧‍👦，".repeat(8)
        );
        let parts = split_telegram_html_parts(&cjk_zwj, 48);
        assert!(parts.len() >= 2);
        for (idx, part) in parts.iter().enumerate() {
            assert!(part.chars().count() <= 48, "part {idx}: {part}");
            assert_eq!(part.matches("<b>").count(), part.matches("</b>").count());
            // Neither a dangling ZWJ nor a torn half-flag may appear at chunk edges!
            let stripped = strip_telegram_html_tags(part);
            assert!(!stripped.starts_with('\u{200D}') && !stripped.ends_with('\u{200D}'));
            let ri_count = stripped
                .chars()
                .filter(|&c| ('\u{1F1E6}'..='\u{1F1FF}').contains(&c))
                .count();
            assert_eq!(ri_count % 2, 0, "torn flag in part {idx}: {part}");
        }
        assert!(parts[0].ends_with("。</b>"), "expected CJK sentence break: {}", parts[0]);

        // 9-char decimal/hex numeric HTML entities (`&#128640;`, `&#x1F680;`) decode cleanly & never split
        assert_eq!(
            strip_telegram_html_tags("<b>&#128640; &amp; &#x1F680; &#39;ok&#39;</b>"),
            "🚀 & 🚀 'ok'"
        );

        // Out-of-order closing tags (`<b><i>text</b> tail</i>`) emit strictly valid LIFO nesting
        let repaired = split_telegram_html_parts("<b><i>alpha</b> beta</i> ".repeat(4).trim(), 36);
        for part in &repaired {
            assert!(!part.contains("<b><i>alpha</b>"), "interleaved close tag leaked: {part}");
            assert_eq!(part.matches("<b>").count(), part.matches("</b>").count());
            assert_eq!(part.matches("<i>").count(), part.matches("</i>").count());
        }
    }
}
