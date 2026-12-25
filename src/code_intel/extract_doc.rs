use crate::code_intel::lexer::normalize_signature;
use crate::code_intel::types::{
    FileOutline, ImportDecl, Language, LineIndex, RefKind, SymbolDef, SymbolId, SymbolKind,
    SymbolRef, Visibility,
};

#[derive(Clone)]
struct HeadingScope {
    level: usize,
    id: SymbolId,
    qname: String,
    def_index: usize,
}

/// Extracts hierarchical ATX (`#`..`######`) & Setext (`===`/`---`) headings and local relative links from Markdown.
pub fn extract_markdown_outline(file_path: &str, source: &str) -> FileOutline {
    let index = LineIndex::new(source);
    let mut imports = Vec::new();
    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references = Vec::new();
    let mut stack: Vec<HeadingScope> = Vec::new();

    let mut in_fence: Option<&str> = None;
    let mut byte_cursor = 0usize;
    let lines: Vec<&str> = source.split('\n').collect();

    let mut line_idx = 0usize;
    while line_idx < lines.len() {
        let raw_line = lines[line_idx];
        let line_len_with_nl = raw_line.len() + usize::from(line_idx + 1 < lines.len());
        let trimmed = raw_line.trim_end_matches('\r');
        let start_trimmed = trimmed.trim_start();

        if let Some(fence_marker) = in_fence {
            if start_trimmed.starts_with(fence_marker) {
                in_fence = None;
            }
            byte_cursor += line_len_with_nl;
            line_idx += 1;
            continue;
        }
        if start_trimmed.starts_with("```") {
            in_fence = Some("```");
            byte_cursor += line_len_with_nl;
            line_idx += 1;
            continue;
        }
        if start_trimmed.starts_with("~~~") {
            in_fence = Some("~~~");
            byte_cursor += line_len_with_nl;
            line_idx += 1;
            continue;
        }

        // Check ATX heading `# Heading`
        let mut parsed_heading: Option<(usize, String, usize, usize)> = None;
        let hashes = start_trimmed.bytes().take_while(|b| *b == b'#').count();
        if (1..=6).contains(&hashes) && start_trimmed[hashes..].starts_with(' ') {
            let title = start_trimmed[hashes..]
                .trim()
                .trim_end_matches('#')
                .trim()
                .to_string();
            if !title.is_empty() {
                parsed_heading = Some((hashes, title, byte_cursor, byte_cursor + trimmed.len()));
            }
        } else if !start_trimmed.is_empty()
            && line_idx + 1 < lines.len()
            && !start_trimmed.starts_with(['-', '*', '>', '|'])
        {
            // Check Setext underline (`===` -> H1, `---` -> H2)
            let next_trimmed = lines[line_idx + 1].trim();
            if next_trimmed.len() >= 3 && next_trimmed.bytes().all(|b| b == b'=') {
                let end_b = byte_cursor + line_len_with_nl + lines[line_idx + 1].trim_end_matches('\r').len();
                parsed_heading = Some((1, start_trimmed.trim().to_string(), byte_cursor, end_b));
            } else if next_trimmed.len() >= 3 && next_trimmed.bytes().all(|b| b == b'-') {
                let end_b = byte_cursor + line_len_with_nl + lines[line_idx + 1].trim_end_matches('\r').len();
                parsed_heading = Some((2, start_trimmed.trim().to_string(), byte_cursor, end_b));
            }
        }

        if let Some((level, title, h_start, h_end)) = parsed_heading {
            while let Some(top) = stack.last() {
                if top.level >= level {
                    let closed = stack.pop().unwrap();
                    let close_end = h_start.saturating_sub(1);
                    if let Some(def) = definitions.get_mut(closed.def_index)
                        && close_end > def.span.end_byte
                    {
                        def.span = index.span(def.span.start_byte, close_end, source);
                    }
                } else {
                    break;
                }
            }

            let qname = match stack.last() {
                Some(parent) => format!("{} > {title}", parent.qname),
                None => title.clone(),
            };
            let sel_span = index.span(h_start, h_end, source);
            let sig = format!("{} {title}", "#".repeat(level));
            let def = SymbolDef::new(
                file_path,
                title,
                qname.clone(),
                SymbolKind::Heading,
                Visibility::Public,
                sel_span,
                sel_span,
                sig,
            )
            .with_parent(stack.last().map(|s| s.id));
            let id = def.id;
            let def_index = definitions.len();
            definitions.push(def);
            stack.push(HeadingScope {
                level,
                id,
                qname,
                def_index,
            });
        }

        // Scan Markdown inline links `[label](target)` outside code fences.
        scan_markdown_links_in_line(
            trimmed,
            byte_cursor,
            file_path,
            &index,
            source,
            stack.last().map(|s| s.id),
            &mut imports,
            &mut references,
        );

        byte_cursor += line_len_with_nl;
        line_idx += 1;
    }

    for open in stack {
        if let Some(def) = definitions.get_mut(open.def_index) {
            def.span = index.span(def.span.start_byte, source.len(), source);
        }
    }

    FileOutline::new(
        file_path,
        Language::Markdown,
        source,
        index.line_count(),
        imports,
        definitions,
        references,
    )
}

#[allow(clippy::too_many_arguments)]
fn scan_markdown_links_in_line(
    line: &str,
    line_byte_start: usize,
    file_path: &str,
    index: &LineIndex,
    source: &str,
    enclosing: Option<SymbolId>,
    imports: &mut Vec<ImportDecl>,
    references: &mut Vec<SymbolRef>,
) {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'[' {
            if let Some(close_bracket) = line[i + 1..].find(']') {
                let after_bracket = i + 1 + close_bracket + 1;
                if bytes.get(after_bracket) == Some(&b'(')
                    && let Some(close_paren) = line[after_bracket + 1..].find(')')
                {
                    let target_raw = line[after_bracket + 1..after_bracket + 1 + close_paren].trim();
                    let target_no_title = target_raw.split_whitespace().next().unwrap_or("");
                    if is_local_doc_link(target_no_title) {
                        let (path_part, anchor_opt) = match target_no_title.split_once('#') {
                            Some((p, a)) => (p, Some(a)),
                            None => (target_no_title, None),
                        };
                        let clean_path = path_part.strip_prefix("file://").unwrap_or(path_part);
                        if !clean_path.is_empty() {
                            let span = index.span(
                                line_byte_start + i,
                                line_byte_start + after_bracket + 1 + close_paren + 1,
                                source,
                            );
                            let relative_up = clean_path
                                .split('/')
                                .take_while(|s| *s == "..")
                                .count();
                            let segs: Vec<String> = clean_path
                                .split('/')
                                .filter(|s| !s.is_empty() && *s != "." && *s != "..")
                                .map(str::to_string)
                                .collect();
                            imports.push(ImportDecl {
                                raw_specifier: clean_path.to_string(),
                                module_path: segs,
                                items: Vec::new(),
                                namespace_alias: None,
                                is_wildcard: false,
                                is_relative: !clean_path.starts_with('/'),
                                relative_up,
                                span,
                            });
                            let ref_target = anchor_opt
                                .filter(|a| !a.is_empty())
                                .unwrap_or(clean_path);
                            references.push(SymbolRef::new(
                                file_path,
                                ref_target.to_string(),
                                RefKind::DocLink,
                                span,
                                enclosing,
                            ));
                        }
                    }
                    i = after_bracket + 1 + close_paren + 1;
                    continue;
                }
            }
        }
        i += 1;
    }
}

fn is_local_doc_link(target: &str) -> bool {
    !target.is_empty()
        && !target.starts_with('#')
        && !target.starts_with("http://")
        && !target.starts_with("https://")
        && !target.starts_with("mailto:")
        && !target.starts_with("data:")
}

/// Extracts `[table]` / `[[array_table]]` section hierarchies, keys, and `path = "..."` dependencies from TOML.
pub fn extract_toml_outline(file_path: &str, source: &str) -> FileOutline {
    let index = LineIndex::new(source);
    let mut imports = Vec::new();
    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references = Vec::new();

    let mut current_section: Option<(String, SymbolId, usize)> = None;
    let mut bracket_balance = 0i32;
    let mut in_multiline_str: Option<&str> = None;
    let mut byte_cursor = 0usize;
    let lines: Vec<&str> = source.split('\n').collect();

    for (line_idx, raw_line) in lines.iter().enumerate() {
        let line_len_with_nl = raw_line.len() + usize::from(line_idx + 1 < lines.len());
        let trimmed_cr = raw_line.trim_end_matches('\r');
        let line_no_comment = strip_toml_comment(trimmed_cr);
        let trimmed = line_no_comment.trim();

        if let Some(delim) = in_multiline_str {
            if trimmed_cr.contains(delim) {
                in_multiline_str = None;
            }
            byte_cursor += line_len_with_nl;
            continue;
        }

        if trimmed.is_empty() {
            byte_cursor += line_len_with_nl;
            continue;
        }

        if bracket_balance == 0 && trimmed.starts_with('[') && trimmed.ends_with(']') {
            if let Some((_, _, prev_idx)) = current_section.take()
                && let Some(prev_def) = definitions.get_mut(prev_idx)
            {
                prev_def.span = index.span(prev_def.span.start_byte, byte_cursor.saturating_sub(1), source);
            }

            let is_array_table = trimmed.starts_with("[[") && trimmed.ends_with("]]");
            let header_inner = if is_array_table {
                trimmed[2..trimmed.len() - 2].trim()
            } else {
                trimmed[1..trimmed.len() - 1].trim()
            };

            if !header_inner.is_empty() {
                let parent_id = find_toml_parent_section(&definitions, header_inner);
                let sel_span = index.span(byte_cursor, byte_cursor + trimmed_cr.len(), source);
                let def = SymbolDef::new(
                    file_path,
                    header_inner.to_string(),
                    header_inner.to_string(),
                    SymbolKind::SectionKey,
                    Visibility::Public,
                    sel_span,
                    sel_span,
                    trimmed.to_string(),
                )
                .with_parent(parent_id);
                let id = def.id;
                let idx = definitions.len();
                definitions.push(def);
                current_section = Some((header_inner.to_string(), id, idx));
            }
            byte_cursor += line_len_with_nl;
            continue;
        }

        if bracket_balance == 0
            && let Some((key_raw, val_raw)) = trimmed.split_once('=')
        {
            let key = key_raw.trim().trim_matches(['"', '\'']);
            let val = val_raw.trim();
            if !key.is_empty() {
                let qname = match &current_section {
                    Some((sec, _, _)) => format!("{sec}.{key}"),
                    None => key.to_string(),
                };
                let span = index.span(byte_cursor, byte_cursor + trimmed_cr.len(), source);
                definitions.push(
                    SymbolDef::new(
                        file_path,
                        key.to_string(),
                        qname,
                        SymbolKind::Property,
                        Visibility::Public,
                        span,
                        span,
                        normalize_signature(trimmed),
                    )
                    .with_parent(current_section.as_ref().map(|(_, id, _)| *id)),
                );

                // Extract `path = "../subcrate"` dependency links.
                if key == "path" || val.contains("path") {
                    extract_toml_path_value(
                        key,
                        val,
                        span,
                        file_path,
                        current_section.as_ref().map(|(_, id, _)| *id),
                        &mut imports,
                        &mut references,
                    );
                }
            }
            if val.starts_with("\"\"\"") {
                if !val[3..].contains("\"\"\"") {
                    in_multiline_str = Some("\"\"\"");
                }
            } else if val.starts_with("'''") && !val[3..].contains("'''") {
                in_multiline_str = Some("'''");
            }
        }

        for b in trimmed.bytes() {
            match b {
                b'[' | b'{' => bracket_balance += 1,
                b']' | b'}' => bracket_balance -= 1,
                _ => {}
            }
        }
        bracket_balance = bracket_balance.max(0);
        byte_cursor += line_len_with_nl;
    }

    if let Some((_, _, prev_idx)) = current_section
        && let Some(prev_def) = definitions.get_mut(prev_idx)
    {
        prev_def.span = index.span(prev_def.span.start_byte, source.len(), source);
    }

    FileOutline::new(
        file_path,
        Language::Toml,
        source,
        index.line_count(),
        imports,
        definitions,
        references,
    )
}

fn find_toml_parent_section(definitions: &[SymbolDef], section: &str) -> Option<SymbolId> {
    let mut best: Option<(usize, SymbolId)> = None;
    for def in definitions {
        if def.kind == SymbolKind::SectionKey
            && section.len() > def.qualified_name.len()
            && section.starts_with(&def.qualified_name)
            && section.as_bytes().get(def.qualified_name.len()) == Some(&b'.')
        {
            let len = def.qualified_name.len();
            if best.is_none_or(|(b_len, _)| len > b_len) {
                best = Some((len, def.id));
            }
        }
    }
    best.map(|(_, id)| id)
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let bytes = line.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'\\' if in_dq => i += 1,
            b'"' if !in_sq => in_dq = !in_dq,
            b'\'' if !in_dq => in_sq = !in_sq,
            b'#' if !in_dq && !in_sq => return &line[..i],
            _ => {}
        }
        i += 1;
    }
    line
}

fn extract_toml_path_value(
    key: &str,
    val: &str,
    span: crate::code_intel::types::TextSpan,
    file_path: &str,
    enclosing: Option<SymbolId>,
    imports: &mut Vec<ImportDecl>,
    references: &mut Vec<SymbolRef>,
) {
    let candidate = if key == "path" {
        Some(val.trim_matches(['"', '\'']))
    } else if let Some(idx) = val.find("path") {
        val[idx..]
            .split_once('=')
            .map(|(_, rhs)| rhs.trim())
            .and_then(|rhs| {
                let q = rhs.chars().next()?;
                if q == '"' || q == '\'' {
                    rhs[1..].split(q).next()
                } else {
                    None
                }
            })
    } else {
        None
    };

    if let Some(rel) = candidate
        && !rel.is_empty()
    {
        let relative_up = rel.split('/').take_while(|s| *s == "..").count();
        let segs: Vec<String> = rel
            .split('/')
            .filter(|s| !s.is_empty() && *s != "." && *s != "..")
            .map(str::to_string)
            .collect();
        imports.push(ImportDecl {
            raw_specifier: rel.to_string(),
            module_path: segs,
            items: Vec::new(),
            namespace_alias: None,
            is_wildcard: false,
            is_relative: !rel.starts_with('/'),
            relative_up,
            span,
        });
        references.push(SymbolRef::new(
            file_path,
            rel.to_string(),
            RefKind::DocLink,
            span,
            enclosing,
        ));
    }
}
