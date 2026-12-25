use crate::code_intel::lexer::{
    LexToken, SourceScanner, TokenCursor, TokenKind, clean_doc_summary, normalize_signature,
};
use crate::code_intel::types::{
    FileOutline, ImportDecl, Language, LineIndex, ParamSpec, RefKind, SymbolDef, SymbolId,
    SymbolKind, SymbolRef, Visibility,
};

const GO_IGNORABLE: &[&str] = &[
    "break", "case", "chan", "const", "continue", "default", "defer", "else", "fallthrough", "for",
    "func", "go", "goto", "if", "import", "interface", "map", "package", "range", "return",
    "select", "struct", "switch", "type", "var", "bool", "byte", "complex64", "complex128",
    "error", "float32", "float64", "int", "int8", "int16", "int32", "int64", "rune", "string",
    "uint", "uint8", "uint16", "uint32", "uint64", "uintptr", "any", "true", "false", "nil",
    "make", "len", "cap", "new", "append", "copy", "close", "delete", "panic", "recover",
];

pub fn extract_go_outline(file_path: &str, source: &str) -> FileOutline {
    let index = LineIndex::new(source);
    let tokens = SourceScanner::tokenize_all(source, Language::Go);
    let mut cursor = TokenCursor::new(&tokens, true);

    let mut imports = Vec::new();
    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references = Vec::new();
    let mut pending_docs: Vec<String> = Vec::new();

    while let Some(tok) = cursor.peek() {
        if tok.kind == TokenKind::DocComment {
            pending_docs.push(tok.text.clone());
            cursor.next_token();
            continue;
        }
        let item_start = tok.start_byte;
        if tok.is_ident("package") {
            cursor.next_token();
            if let Some(pkg_tok) = cursor.eat_kind(TokenKind::Ident) {
                let sel_span = pkg_tok.span(&index, source);
                definitions.push(
                    SymbolDef::new(
                        file_path, pkg_tok.text.clone(), pkg_tok.text.clone(), SymbolKind::Package,
                        Visibility::Public, index.span(item_start, pkg_tok.end_byte, source),
                        sel_span, format!("package {}", pkg_tok.text),
                    )
                    .with_doc(clean_doc_summary(&pending_docs)),
                );
            }
            pending_docs.clear();
            continue;
        }

        if tok.is_ident("import") {
            cursor.next_token();
            if cursor.eat_kind(TokenKind::LParen).is_some() {
                while let Some(it) = cursor.peek() {
                    if it.kind == TokenKind::RParen {
                        cursor.next_token();
                        break;
                    }
                    parse_single_go_import(&mut cursor, &index, source, &mut imports);
                }
            } else {
                parse_single_go_import(&mut cursor, &index, source, &mut imports);
            }
            pending_docs.clear();
            continue;
        }

        if tok.is_ident("type") {
            cursor.next_token();
            if cursor.eat_kind(TokenKind::LParen).is_some() {
                while let Some(tt) = cursor.peek() {
                    if tt.kind == TokenKind::RParen {
                        cursor.next_token();
                        break;
                    }
                    parse_go_type_spec(
                        &mut cursor, tt.start_byte, file_path, &index, source,
                        &mut pending_docs, &mut definitions, &mut references,
                    );
                }
            } else {
                parse_go_type_spec(
                    &mut cursor, item_start, file_path, &index, source,
                    &mut pending_docs, &mut definitions, &mut references,
                );
            }
            pending_docs.clear();
            continue;
        }

        if tok.is_ident("func") {
            cursor.next_token();
            let mut receiver_type: Option<String> = None;
            if cursor.eat_kind(TokenKind::LParen).is_some() {
                let mut depth = 1usize;
                let mut recv_idents = Vec::new();
                while let Some(rt) = cursor.next_token() {
                    match rt.kind {
                        TokenKind::LParen => depth += 1,
                        TokenKind::RParen => {
                            depth -= 1;
                            if depth == 0 {
                                break;
                            }
                        }
                        TokenKind::Ident if !GO_IGNORABLE.contains(&rt.text.as_str()) => {
                            recv_idents.push(rt.clone());
                        }
                        _ => {}
                    }
                }
                if let Some(last_id) = recv_idents.last() {
                    receiver_type = Some(last_id.text.clone());
                    references.push(SymbolRef::new(
                        file_path, last_id.text.clone(), RefKind::TypeRef, last_id.span(&index, source), None,
                    ));
                }
            }

            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let sel_span = name_tok.span(&index, source);
                let _ = cursor.skip_balanced(TokenKind::LBracket, TokenKind::RBracket);
                let mut sig_end = sel_span.end_byte;
                let params = parse_go_params(&mut cursor, &index, source, file_path, &mut sig_end, &mut references);

                let rt_start = cursor.peek().map_or(sig_end, |t| t.start_byte);
                let mut rt_end = rt_start;
                while let Some(rt) = cursor.peek() {
                    if rt.kind == TokenKind::LBrace {
                        break;
                    }
                    if rt.kind == TokenKind::Ident && !GO_IGNORABLE.contains(&rt.text.as_str()) {
                        references.push(SymbolRef::new(
                            file_path, rt.text.clone(), RefKind::TypeRef, rt.span(&index, source), None,
                        ));
                    }
                    rt_end = rt.end_byte;
                    sig_end = rt_end;
                    cursor.next_token();
                }
                let return_type = (rt_end > rt_start).then(|| {
                    normalize_signature(index.span(rt_start, rt_end, source).slice_safe(source))
                });

                let (kind, qname, parent_id) = if let Some(recv) = receiver_type {
                    let pid = definitions.iter().rev().find(|d| d.name == recv && d.kind.is_type_definition()).map(|d| d.id);
                    (SymbolKind::Method, format!("{recv}.{name}"), pid)
                } else {
                    (SymbolKind::Function, name.clone(), None)
                };

                let sig = normalize_signature(index.span(item_start, sig_end, source).slice_safe(source));
                let id = SymbolId::derive(file_path, &qname, kind, index.line_col(item_start, source).line);
                let full_end = scan_go_body_refs(&mut cursor, &index, source, file_path, Some(id), &mut references)
                    .unwrap_or(sig_end);

                definitions.push(
                    SymbolDef::new(
                        file_path, name.clone(), qname, kind, go_visibility(&name),
                        index.span(item_start, full_end, source), sel_span, sig,
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(parent_id)
                    .with_callable(params, return_type),
                );
                pending_docs.clear();
                continue;
            }
        }

        if tok.is_ident("const") || tok.is_ident("var") {
            let kind = if tok.is_ident("const") { SymbolKind::Constant } else { SymbolKind::Variable };
            cursor.next_token();
            if cursor.eat_kind(TokenKind::LParen).is_some() {
                while let Some(vt) = cursor.peek() {
                    if vt.kind == TokenKind::RParen {
                        cursor.next_token();
                        break;
                    }
                    if vt.kind == TokenKind::Ident && vt.at_line_start {
                        let v_tok = vt.clone();
                        cursor.next_token();
                        let sel_span = v_tok.span(&index, source);
                        definitions.push(SymbolDef::new(
                            file_path, v_tok.text.clone(), v_tok.text.clone(), kind,
                            go_visibility(&v_tok.text), sel_span, sel_span, v_tok.text,
                        ));
                        continue;
                    }
                    cursor.next_token();
                }
            } else if let Some(v_tok) = cursor.eat_kind(TokenKind::Ident) {
                let sel_span = v_tok.span(&index, source);
                let kw_label = if kind == SymbolKind::Constant { "const" } else { "var" };
                definitions.push(SymbolDef::new(
                    file_path, v_tok.text.clone(), v_tok.text.clone(), kind,
                    go_visibility(&v_tok.text), sel_span, sel_span, format!("{kw_label} {}", v_tok.text),
                ));
            }
            pending_docs.clear();
            continue;
        }

        pending_docs.clear();
        cursor.next_token();
    }

    FileOutline::new(file_path, Language::Go, source, index.line_count(), imports, definitions, references)
}

fn parse_single_go_import(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    imports: &mut Vec<ImportDecl>,
) {
    let mut alias = None;
    let mut is_wildcard = false;
    let start_b = cursor.peek().map_or(0, |t| t.start_byte);
    if cursor.eat_kind(TokenKind::Dot).is_some() {
        is_wildcard = true;
    } else if let Some(id) = cursor.eat_kind(TokenKind::Ident) {
        alias = Some(id.text.clone());
    }
    if let Some(lit) = cursor.eat_kind(TokenKind::StringLit) {
        let raw = lit.text.trim_matches(['"', '`']);
        let segs: Vec<String> = raw.split('/').filter(|s| !s.is_empty()).map(str::to_string).collect();
        let ns = alias.or_else(|| segs.last().cloned());
        imports.push(ImportDecl {
            raw_specifier: raw.to_string(),
            module_path: segs,
            items: Vec::new(),
            namespace_alias: ns,
            is_wildcard,
            is_relative: raw.starts_with("./") || raw.starts_with("../"),
            relative_up: 0,
            span: index.span(start_b, lit.end_byte, source),
        });
    } else {
        cursor.next_token();
    }
}

#[allow(clippy::too_many_arguments)]
fn parse_go_type_spec(
    cursor: &mut TokenCursor<'_>,
    item_start: usize,
    file_path: &str,
    index: &LineIndex,
    source: &str,
    pending_docs: &mut Vec<String>,
    definitions: &mut Vec<SymbolDef>,
    references: &mut Vec<SymbolRef>,
) {
    let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) else {
        cursor.next_token();
        return;
    };
    let name = name_tok.text.clone();
    let sel_span = name_tok.span(index, source);
    let _ = cursor.skip_balanced(TokenKind::LBracket, TokenKind::RBracket);
    let _ = cursor.eat_kind(TokenKind::Assign);

    let is_struct = cursor.eat_ident("struct").is_some();
    let is_iface = !is_struct && cursor.eat_ident("interface").is_some();
    if is_struct || is_iface {
        let kind = if is_iface { SymbolKind::Interface } else { SymbolKind::Struct };
        let parent_id = SymbolId::derive(file_path, &name, kind, sel_span.start.line);
        let mut end_b = sel_span.end_byte;
        let mut members = Vec::new();

        if cursor.eat_kind(TokenKind::LBrace).is_some() {
            while let Some(mt) = cursor.peek() {
                if mt.kind == TokenKind::RBrace {
                    end_b = mt.end_byte;
                    cursor.next_token();
                    break;
                }
                if mt.kind == TokenKind::Ident && mt.at_line_start {
                    let m_tok = mt.clone();
                    cursor.next_token();
                    if is_iface && cursor.peek().is_some_and(|n| n.kind == TokenKind::LParen) {
                        let mut m_end = m_tok.end_byte;
                        let params = parse_go_params(cursor, index, source, file_path, &mut m_end, references);
                        let m_span = index.span(m_tok.start_byte, m_end, source);
                        members.push(
                            SymbolDef::new(
                                file_path, m_tok.text.clone(), format!("{name}.{}", m_tok.text),
                                SymbolKind::Method, go_visibility(&m_tok.text), m_span,
                                m_tok.span(index, source), normalize_signature(m_span.slice_safe(source)),
                            )
                            .with_parent(Some(parent_id))
                            .with_callable(params, None),
                        );
                        continue;
                    } else if !is_iface
                        && cursor.peek().is_some_and(|n| {
                            n.line == m_tok.line
                                && matches!(n.kind, TokenKind::Ident | TokenKind::Star | TokenKind::LBracket)
                        })
                    {
                        let f_span = m_tok.span(index, source);
                        members.push(
                            SymbolDef::new(
                                file_path, m_tok.text.clone(), format!("{name}.{}", m_tok.text),
                                SymbolKind::Field, go_visibility(&m_tok.text), f_span, f_span, m_tok.text,
                            )
                            .with_parent(Some(parent_id)),
                        );
                        continue;
                    } else if !GO_IGNORABLE.contains(&m_tok.text.as_str()) {
                        references.push(SymbolRef::new(
                            file_path, m_tok.text.clone(), RefKind::Inherit, m_tok.span(index, source), Some(parent_id),
                        ));
                        continue;
                    }
                }
                if mt.kind == TokenKind::Ident && !GO_IGNORABLE.contains(&mt.text.as_str()) {
                    references.push(SymbolRef::new(
                        file_path, mt.text.clone(), RefKind::TypeRef, mt.span(index, source), Some(parent_id),
                    ));
                }
                cursor.next_token();
            }
        }
        let kw_label = if is_iface { "interface" } else { "struct" };
        definitions.push(
            SymbolDef::new(
                file_path, name.clone(), name, kind, go_visibility(&name_tok.text),
                index.span(item_start, end_b, source), sel_span, format!("type {} {kw_label}", name_tok.text),
            )
            .with_doc(clean_doc_summary(pending_docs)),
        );
        definitions.extend(members);
    } else {
        let mut end_b = sel_span.end_byte;
        if let Some(target_tok) = cursor.eat_kind(TokenKind::Ident) {
            end_b = target_tok.end_byte;
            if !GO_IGNORABLE.contains(&target_tok.text.as_str()) {
                references.push(SymbolRef::new(
                    file_path, target_tok.text.clone(), RefKind::TypeRef, target_tok.span(index, source), None,
                ));
            }
        }
        let span = index.span(item_start, end_b, source);
        definitions.push(
            SymbolDef::new(
                file_path, name.clone(), name, SymbolKind::TypeAlias, go_visibility(&name_tok.text),
                span, sel_span, normalize_signature(span.slice_safe(source)),
            )
            .with_doc(clean_doc_summary(pending_docs)),
        );
    }
}

pub(crate) fn parse_go_params(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    sig_end: &mut usize,
    references: &mut Vec<SymbolRef>,
) -> Vec<ParamSpec> {
    let mut params = Vec::new();
    if cursor.eat_kind(TokenKind::LParen).is_none() {
        return params;
    }
    let mut depth = 1usize;
    let mut chunk: Vec<LexToken> = Vec::new();
    while let Some(tok) = cursor.next_token() {
        *sig_end = tok.end_byte;
        match tok.kind {
            TokenKind::LParen | TokenKind::LBracket => {
                depth += 1;
                chunk.push(tok.clone());
            }
            TokenKind::RParen | TokenKind::RBracket => {
                depth -= 1;
                if depth == 0 {
                    if let Some(p) = build_go_param(&chunk, index, source, file_path, references) {
                        params.push(p);
                    }
                    break;
                }
                chunk.push(tok.clone());
            }
            TokenKind::Comma if depth == 1 => {
                if let Some(p) = build_go_param(&chunk, index, source, file_path, references) {
                    params.push(p);
                }
                chunk.clear();
            }
            _ => chunk.push(tok.clone()),
        }
    }
    params
}

fn build_go_param(
    chunk: &[LexToken],
    index: &LineIndex,
    source: &str,
    file_path: &str,
    references: &mut Vec<SymbolRef>,
) -> Option<ParamSpec> {
    let first = chunk.first()?;
    let is_variadic = chunk.iter().any(|t| t.kind == TokenKind::Ellipsis);
    for t in chunk.iter().skip(1) {
        if t.kind == TokenKind::Ident && !GO_IGNORABLE.contains(&t.text.as_str()) {
            references.push(SymbolRef::new(file_path, t.text.clone(), RefKind::TypeRef, t.span(index, source), None));
        }
    }
    let (name, type_annotation) = if chunk.len() >= 2 && first.kind == TokenKind::Ident {
        let rest = &chunk[1..];
        let ty = rest.first().zip(rest.last()).map(|(f, l)| {
            normalize_signature(index.span(f.start_byte, l.end_byte, source).slice_safe(source))
        });
        (first.text.clone(), ty)
    } else {
        ("_".to_string(), Some(first.text.clone()))
    };
    Some(ParamSpec { name, type_annotation, default_value: None, is_variadic })
}

fn scan_go_body_refs(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    enclosing: Option<SymbolId>,
    references: &mut Vec<SymbolRef>,
) -> Option<usize> {
    cursor.eat_kind(TokenKind::LBrace)?;
    let mut depth = 1usize;
    let mut end_byte = 0usize;
    let mut prev_ident: Option<String> = None;
    let mut prev_was_dot = false;

    while let Some(tok) = cursor.next_token() {
        end_byte = tok.end_byte;
        match tok.kind {
            TokenKind::LBrace => depth += 1,
            TokenKind::RBrace => {
                depth -= 1;
                if depth == 0 {
                    return Some(end_byte);
                }
            }
            TokenKind::Dot => {
                prev_was_dot = true;
                continue;
            }
            TokenKind::Ident => {
                if !GO_IGNORABLE.contains(&tok.text.as_str())
                    && cursor.peek().is_some_and(|n| n.kind == TokenKind::LParen)
                {
                    references.push(
                        SymbolRef::new(file_path, tok.text.clone(), RefKind::Call, tok.span(index, source), enclosing)
                            .with_qualifier(prev_was_dot.then(|| prev_ident.clone()).flatten()),
                    );
                }
                prev_ident = Some(tok.text.clone());
                prev_was_dot = false;
                continue;
            }
            _ => {}
        }
        prev_ident = None;
        prev_was_dot = false;
    }
    Some(end_byte)
}

fn go_visibility(name: &str) -> Visibility {
    if name.chars().next().is_some_and(char::is_uppercase) {
        Visibility::Public
    } else {
        Visibility::PackagePrivate
    }
}
