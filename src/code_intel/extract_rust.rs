use crate::code_intel::extract_rust_refs::{
    is_rust_ignorable, parse_adt_body, parse_rust_params, parse_rust_use_stmt,
    parse_rust_visibility, scan_rust_body_refs,
};
use crate::code_intel::lexer::{
    LexToken, SourceScanner, TokenCursor, TokenKind, clean_doc_summary, normalize_signature,
};
use crate::code_intel::types::{
    FileOutline, ImportDecl, Language, LineIndex, RefKind, SymbolDef, SymbolId, SymbolKind,
    SymbolRef, Visibility,
};

#[derive(Clone)]
struct ScopeEntry {
    name: String,
    symbol_id: Option<SymbolId>,
    brace_depth: usize,
}

pub fn extract_rust_outline(file_path: &str, source: &str) -> FileOutline {
    let index = LineIndex::new(source);
    let tokens = SourceScanner::tokenize_all(source, Language::Rust);
    let mut cursor = TokenCursor::new(&tokens, true);

    let mut imports = Vec::new();
    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references = Vec::new();
    let mut pending_docs: Vec<String> = Vec::new();
    let mut pending_attrs: Vec<String> = Vec::new();
    let mut brace_depth = 0usize;
    let mut scopes: Vec<ScopeEntry> = Vec::new();

    while let Some(tok) = cursor.peek() {
        while scopes.last().is_some_and(|s| brace_depth < s.brace_depth) {
            scopes.pop();
        }
        match tok.kind {
            TokenKind::DocComment => {
                pending_docs.push(tok.text.clone());
                cursor.next_token();
                continue;
            }
            TokenKind::Hash => {
                let attr_start = tok.start_byte;
                cursor.next_token();
                let is_inner = cursor.eat_kind(TokenKind::Bang).is_some();
                if cursor.peek().is_some_and(|t| t.kind == TokenKind::LBracket)
                    && let Some(end_tok) = cursor.skip_balanced(TokenKind::LBracket, TokenKind::RBracket)
                {
                    if !is_inner {
                        let raw = index.span(attr_start, end_tok.end_byte, source).slice_safe(source);
                        pending_attrs.push(normalize_signature(raw));
                    }
                    continue;
                }
            }
            TokenKind::LBrace => {
                brace_depth += 1;
                pending_docs.clear();
                pending_attrs.clear();
                cursor.next_token();
                continue;
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                while scopes.last().is_some_and(|s| brace_depth < s.brace_depth) {
                    scopes.pop();
                }
                pending_docs.clear();
                pending_attrs.clear();
                cursor.next_token();
                continue;
            }
            _ => {}
        }

        let item_start = tok.start_byte;
        let vis = parse_rust_visibility(&mut cursor);
        let Some(kw) = cursor.peek() else { break };

        if kw.is_ident("use") {
            cursor.next_token();
            parse_rust_use_stmt(&mut cursor, &index, source, file_path, item_start, &mut imports, &mut references);
            pending_docs.clear();
            pending_attrs.clear();
            continue;
        }

        if kw.is_ident("mod") {
            cursor.next_token();
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let qname = qualify_name(&scopes, &name);
                let sel_span = name_tok.span(&index, source);
                if let Some(semi) = cursor.eat_kind(TokenKind::Semicolon) {
                    let span = index.span(item_start, semi.end_byte, source);
                    imports.push(ImportDecl {
                        raw_specifier: format!("mod {name}"),
                        module_path: vec![name.clone()],
                        items: Vec::new(),
                        namespace_alias: Some(name.clone()),
                        is_wildcard: false,
                        is_relative: true,
                        relative_up: 0,
                        span,
                    });
                    definitions.push(
                        SymbolDef::new(
                            file_path,
                            name,
                            qname,
                            SymbolKind::Module,
                            vis.unwrap_or(Visibility::Private),
                            span,
                            sel_span,
                            normalize_signature(span.slice_safe(source)),
                        )
                        .with_doc(clean_doc_summary(&pending_docs))
                        .with_parent(current_parent_id(&scopes))
                        .with_attrs(std::mem::take(&mut pending_attrs)),
                    );
                    pending_docs.clear();
                    continue;
                } else if cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace) {
                    let end_byte = cursor.find_matching_brace_end().unwrap_or(sel_span.end_byte);
                    let span = index.span(item_start, end_byte, source);
                    let def = SymbolDef::new(
                        file_path,
                        name.clone(),
                        qname,
                        SymbolKind::Module,
                        vis.unwrap_or(Visibility::Private),
                        span,
                        sel_span,
                        format!("mod {name}"),
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(current_parent_id(&scopes))
                    .with_attrs(std::mem::take(&mut pending_attrs));
                    let id = def.id;
                    definitions.push(def);
                    pending_docs.clear();
                    cursor.eat_kind(TokenKind::LBrace);
                    brace_depth += 1;
                    scopes.push(ScopeEntry { name, symbol_id: Some(id), brace_depth });
                    continue;
                }
            }
        }

        if kw.is_ident("struct") || kw.is_ident("enum") || kw.is_ident("union") || kw.is_ident("trait") {
            let kind = match kw.text.as_str() {
                "struct" => SymbolKind::Struct,
                "enum" => SymbolKind::Enum,
                "union" => SymbolKind::Union,
                _ => SymbolKind::Trait,
            };
            cursor.next_token();
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let qname = qualify_name(&scopes, &name);
                let sel_span = name_tok.span(&index, source);
                let mut sig_end = sel_span.end_byte;
                while let Some(t) = cursor.peek() {
                    if matches!(t.kind, TokenKind::LBrace | TokenKind::Semicolon) {
                        sig_end = t.start_byte;
                        break;
                    }
                    if kind == SymbolKind::Trait && t.kind == TokenKind::Colon {
                        cursor.next_token();
                        while let Some(st) = cursor.peek() {
                            if st.kind == TokenKind::LBrace || st.is_ident("where") {
                                break;
                            }
                            if st.kind == TokenKind::Ident && !is_rust_ignorable(&st.text) {
                                references.push(SymbolRef::new(
                                    file_path,
                                    st.text.clone(),
                                    RefKind::Inherit,
                                    st.span(&index, source),
                                    current_parent_id(&scopes),
                                ));
                            }
                            sig_end = st.end_byte;
                            cursor.next_token();
                        }
                        continue;
                    }
                    sig_end = t.end_byte;
                    cursor.next_token();
                }
                let sig = normalize_signature(index.span(item_start, sig_end, source).slice_safe(source));
                let start_line = index.line_col(item_start, source).line;
                let adt_id = SymbolId::derive(file_path, &qname, kind, start_line);

                if kind == SymbolKind::Trait && cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace) {
                    let full_end = cursor.find_matching_brace_end().unwrap_or(sig_end);
                    let span = index.span(item_start, full_end, source);
                    definitions.push(
                        SymbolDef::new(
                            file_path,
                            name.clone(),
                            qname,
                            kind,
                            vis.unwrap_or(Visibility::Private),
                            span,
                            sel_span,
                            sig,
                        )
                        .with_doc(clean_doc_summary(&pending_docs))
                        .with_parent(current_parent_id(&scopes))
                        .with_attrs(std::mem::take(&mut pending_attrs)),
                    );
                    pending_docs.clear();
                    cursor.eat_kind(TokenKind::LBrace);
                    brace_depth += 1;
                    scopes.push(ScopeEntry { name, symbol_id: Some(adt_id), brace_depth });
                    continue;
                }

                let mut full_end = sig_end;
                let mut members = Vec::new();
                if cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace) {
                    members = parse_adt_body(
                        &mut cursor,
                        kind,
                        adt_id,
                        &qname,
                        file_path,
                        &index,
                        source,
                        &mut full_end,
                        &mut references,
                    );
                } else if let Some(semi) = cursor.eat_kind(TokenKind::Semicolon) {
                    full_end = semi.end_byte;
                }
                let span = index.span(item_start, full_end, source);
                definitions.push(
                    SymbolDef::new(
                        file_path,
                        name,
                        qname,
                        kind,
                        vis.unwrap_or(Visibility::Private),
                        span,
                        sel_span,
                        sig,
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(current_parent_id(&scopes))
                    .with_attrs(std::mem::take(&mut pending_attrs)),
                );
                definitions.extend(members);
                pending_docs.clear();
                continue;
            }
        }

        if kw.is_ident("impl") {
            cursor.next_token();
            let _ = cursor.skip_angle_generics();
            let mut header_idents: Vec<LexToken> = Vec::new();
            let mut for_pos: Option<usize> = None;
            while let Some(t) = cursor.peek() {
                if t.kind == TokenKind::LBrace {
                    break;
                }
                if t.is_ident("where") {
                    while cursor.peek().is_some_and(|wt| wt.kind != TokenKind::LBrace) {
                        cursor.next_token();
                    }
                    break;
                }
                if t.is_ident("for") {
                    for_pos = Some(header_idents.len());
                } else if t.kind == TokenKind::Ident && !is_rust_ignorable(&t.text) {
                    header_idents.push(t.clone());
                }
                cursor.next_token();
            }

            let target_tok = if let Some(fp) = for_pos {
                if let Some(trait_tok) = header_idents[..fp].last() {
                    references.push(SymbolRef::new(
                        file_path,
                        trait_tok.text.clone(),
                        RefKind::Implement,
                        trait_tok.span(&index, source),
                        current_parent_id(&scopes),
                    ));
                }
                header_idents[fp..].first().cloned()
            } else {
                header_idents.first().cloned()
            };

            if cursor.eat_kind(TokenKind::LBrace).is_some() {
                brace_depth += 1;
                let target_name = target_tok.as_ref().map_or_else(|| "impl".to_string(), |t| t.text.clone());
                if let Some(tt) = &target_tok {
                    references.push(SymbolRef::new(
                        file_path,
                        tt.text.clone(),
                        RefKind::TypeRef,
                        tt.span(&index, source),
                        current_parent_id(&scopes),
                    ));
                }
                let existing_parent = definitions
                    .iter()
                    .rev()
                    .find(|d| d.name == target_name && d.kind.is_type_definition())
                    .map(|d| d.id);
                scopes.push(ScopeEntry { name: target_name, symbol_id: existing_parent, brace_depth });
                pending_docs.clear();
                pending_attrs.clear();
                continue;
            }
        }

        if is_rust_fn_lead(&cursor) {
            while let Some(t) = cursor.next_token() {
                if t.is_ident("fn") {
                    break;
                }
            }
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let in_assoc = scopes.last().is_some_and(|s| {
                    s.symbol_id.is_none()
                        || definitions.iter().any(|d| Some(d.id) == s.symbol_id && d.kind != SymbolKind::Module)
                });
                let kind = if in_assoc { SymbolKind::Method } else { SymbolKind::Function };
                let qname = qualify_name(&scopes, &name);
                let sel_span = name_tok.span(&index, source);
                let _ = cursor.skip_angle_generics();
                let params = parse_rust_params(&mut cursor, &index, source, file_path, &mut references);

                let mut return_type = None;
                if cursor.eat_kind(TokenKind::Arrow).is_some() {
                    let rt_start = cursor.peek().map_or(sel_span.end_byte, |t| t.start_byte);
                    let mut rt_end = rt_start;
                    while let Some(t) = cursor.peek() {
                        if matches!(t.kind, TokenKind::LBrace | TokenKind::Semicolon) || t.is_ident("where") {
                            break;
                        }
                        if t.kind == TokenKind::Ident && !is_rust_ignorable(&t.text) {
                            references.push(SymbolRef::new(
                                file_path,
                                t.text.clone(),
                                RefKind::TypeRef,
                                t.span(&index, source),
                                None,
                            ));
                        }
                        rt_end = t.end_byte;
                        cursor.next_token();
                    }
                    if rt_end > rt_start {
                        return_type = Some(normalize_signature(
                            index.span(rt_start, rt_end, source).slice_safe(source),
                        ));
                    }
                }

                let mut sig_end = sel_span.end_byte;
                while let Some(t) = cursor.peek() {
                    if matches!(t.kind, TokenKind::LBrace | TokenKind::Semicolon) {
                        sig_end = t.start_byte;
                        break;
                    }
                    sig_end = t.end_byte;
                    cursor.next_token();
                }

                let sig = normalize_signature(index.span(item_start, sig_end, source).slice_safe(source));
                let start_line = index.line_col(item_start, source).line;
                let fn_id = SymbolId::derive(file_path, &qname, kind, start_line);
                let full_end = if cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace) {
                    scan_rust_body_refs(&mut cursor, &index, source, file_path, Some(fn_id), &mut references)
                        .unwrap_or(sig_end)
                } else {
                    cursor.eat_kind(TokenKind::Semicolon).map_or(sig_end, |s| s.end_byte)
                };

                let effective_vis = vis.unwrap_or(if in_assoc { Visibility::Public } else { Visibility::Private });
                definitions.push(
                    SymbolDef::new(
                        file_path,
                        name,
                        qname,
                        kind,
                        effective_vis,
                        index.span(item_start, full_end, source),
                        sel_span,
                        sig,
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(current_parent_id(&scopes))
                    .with_callable(params, return_type)
                    .with_attrs(std::mem::take(&mut pending_attrs)),
                );
                pending_docs.clear();
                continue;
            }
        }

        if kw.is_ident("type") || kw.is_ident("const") || kw.is_ident("static") {
            let kind = match kw.text.as_str() {
                "type" => SymbolKind::TypeAlias,
                "const" => SymbolKind::Constant,
                _ => SymbolKind::Static,
            };
            cursor.next_token();
            let _ = cursor.eat_ident("mut");
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let qname = qualify_name(&scopes, &name);
                let sel_span = name_tok.span(&index, source);
                let mut end_byte = sel_span.end_byte;
                while let Some(t) = cursor.peek() {
                    end_byte = t.end_byte;
                    if t.kind == TokenKind::Semicolon {
                        cursor.next_token();
                        break;
                    }
                    if t.kind == TokenKind::LBrace {
                        if let Some(close) = cursor.skip_balanced(TokenKind::LBrace, TokenKind::RBrace) {
                            end_byte = close.end_byte;
                        }
                        continue;
                    }
                    if t.kind == TokenKind::Ident && !is_rust_ignorable(&t.text) {
                        references.push(SymbolRef::new(
                            file_path,
                            t.text.clone(),
                            RefKind::TypeRef,
                            t.span(&index, source),
                            current_parent_id(&scopes),
                        ));
                    }
                    cursor.next_token();
                }
                let span = index.span(item_start, end_byte, source);
                definitions.push(
                    SymbolDef::new(
                        file_path,
                        name,
                        qname,
                        kind,
                        vis.unwrap_or(Visibility::Private),
                        span,
                        sel_span,
                        normalize_signature(span.slice_safe(source)),
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(current_parent_id(&scopes))
                    .with_attrs(std::mem::take(&mut pending_attrs)),
                );
                pending_docs.clear();
                continue;
            }
        }

        if kw.is_ident("macro_rules") {
            cursor.next_token();
            let _ = cursor.eat_kind(TokenKind::Bang);
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let qname = qualify_name(&scopes, &name);
                let sel_span = name_tok.span(&index, source);
                let mut end_byte = sel_span.end_byte;
                if let Some(open) = cursor.peek() {
                    let close_opt = match open.kind {
                        TokenKind::LBrace => cursor.skip_balanced(TokenKind::LBrace, TokenKind::RBrace),
                        TokenKind::LParen => cursor.skip_balanced(TokenKind::LParen, TokenKind::RParen),
                        TokenKind::LBracket => cursor.skip_balanced(TokenKind::LBracket, TokenKind::RBracket),
                        _ => None,
                    };
                    if let Some(c) = close_opt {
                        end_byte = c.end_byte;
                    }
                }
                let _ = cursor.eat_kind(TokenKind::Semicolon);
                let is_exported = pending_attrs.iter().any(|a| a.contains("macro_export"));
                definitions.push(
                    SymbolDef::new(
                        file_path,
                        name.clone(),
                        qname,
                        SymbolKind::Macro,
                        if is_exported { Visibility::Public } else { Visibility::Crate },
                        index.span(item_start, end_byte, source),
                        sel_span,
                        format!("macro_rules! {name}"),
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(current_parent_id(&scopes))
                    .with_attrs(std::mem::take(&mut pending_attrs)),
                );
                pending_docs.clear();
                continue;
            }
        }

        pending_docs.clear();
        pending_attrs.clear();
        if kw.kind == TokenKind::Ident && cursor.peek_n(1).is_some_and(|n| n.kind == TokenKind::Bang) {
            let mac_tok = kw.clone();
            cursor.next_token();
            cursor.next_token();
            references.push(SymbolRef::new(
                file_path,
                mac_tok.text.clone(),
                RefKind::MacroInvoke,
                mac_tok.span(&index, source),
                current_parent_id(&scopes),
            ));
            continue;
        }
        cursor.next_token();
    }

    FileOutline::new(file_path, Language::Rust, source, index.line_count(), imports, definitions, references)
}

fn is_rust_fn_lead(cursor: &TokenCursor<'_>) -> bool {
    let mut offset = 0;
    while let Some(tok) = cursor.peek_n(offset) {
        if tok.is_ident("fn") {
            return true;
        }
        if matches!(tok.text.as_str(), "async" | "const" | "unsafe" | "default") {
            offset += 1;
        } else if tok.is_ident("extern") {
            offset += 1 + usize::from(cursor.peek_n(offset + 1).is_some_and(|n| n.kind == TokenKind::StringLit));
        } else {
            break;
        }
    }
    false
}

fn qualify_name(scopes: &[ScopeEntry], name: &str) -> String {
    if scopes.is_empty() {
        name.to_string()
    } else {
        let mut out = String::new();
        for s in scopes {
            out.push_str(&s.name);
            out.push_str("::");
        }
        out.push_str(name);
        out
    }
}

fn current_parent_id(scopes: &[ScopeEntry]) -> Option<SymbolId> {
    scopes.iter().rev().find_map(|s| s.symbol_id)
}
