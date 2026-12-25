use crate::code_intel::extract_ts_imports::{
    build_js_import_decl, detect_arrow_fn, is_ts_ignorable, parse_es_import, parse_es_reexport,
    parse_ts_params, scan_ts_block_refs, scan_ts_expr_refs,
};
use crate::code_intel::lexer::{
    LexToken, SourceScanner, TokenCursor, TokenKind, clean_doc_summary, normalize_signature,
};
use crate::code_intel::types::{
    FileOutline, Language, LineIndex, RefKind, SymbolDef, SymbolId, SymbolKind, SymbolRef,
    Visibility,
};

#[derive(Clone)]
struct TsScope {
    name: String,
    id: SymbolId,
    kind: SymbolKind,
    brace_depth: usize,
}

pub fn extract_ts_js_outline(file_path: &str, source: &str, language: Language) -> FileOutline {
    let index = LineIndex::new(source);
    let tokens = SourceScanner::tokenize_all(source, language);
    let mut cursor = TokenCursor::new(&tokens, true);

    let mut imports = Vec::new();
    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references = Vec::new();
    let mut scopes: Vec<TsScope> = Vec::new();
    let mut pending_docs: Vec<String> = Vec::new();
    let mut pending_decorators: Vec<String> = Vec::new();
    let mut brace_depth = 0usize;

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
            TokenKind::At => {
                let dec_start = tok.start_byte;
                cursor.next_token();
                let mut dec_end = tok.end_byte;
                if let Some(first_dt) = cursor.eat_kind(TokenKind::Ident) {
                    references.push(SymbolRef::new(
                        file_path,
                        first_dt.text.clone(),
                        RefKind::Call,
                        first_dt.span(&index, source),
                        scopes.last().map(|s| s.id),
                    ));
                    dec_end = first_dt.end_byte;
                    while cursor.eat_kind(TokenKind::Dot).is_some() {
                        if let Some(seg) = cursor.eat_kind(TokenKind::Ident) {
                            dec_end = seg.end_byte;
                        } else {
                            break;
                        }
                    }
                }
                if cursor.peek().is_some_and(|t| t.kind == TokenKind::LParen)
                    && let Some(close) = cursor.skip_balanced(TokenKind::LParen, TokenKind::RParen)
                {
                    dec_end = close.end_byte;
                }
                pending_decorators.push(normalize_signature(
                    index.span(dec_start, dec_end, source).slice_safe(source),
                ));
                continue;
            }
            TokenKind::LBrace => {
                brace_depth += 1;
                pending_docs.clear();
                cursor.next_token();
                continue;
            }
            TokenKind::RBrace => {
                brace_depth = brace_depth.saturating_sub(1);
                while scopes.last().is_some_and(|s| brace_depth < s.brace_depth) {
                    scopes.pop();
                }
                pending_docs.clear();
                cursor.next_token();
                continue;
            }
            _ => {}
        }

        if tok.is_ident("import") {
            parse_es_import(&mut cursor, &index, source, file_path, &mut imports, &mut references);
            pending_docs.clear();
            pending_decorators.clear();
            continue;
        }

        let item_start = tok.start_byte;
        let mut is_exported = false;
        let mut member_vis = Visibility::Public;

        while let Some(m) = cursor.peek() {
            if m.is_ident("export") {
                is_exported = true;
                cursor.next_token();
                if cursor.peek().is_some_and(|n| matches!(n.kind, TokenKind::LBrace | TokenKind::Star)) {
                    parse_es_reexport(&mut cursor, &index, source, item_start, &mut imports);
                    break;
                }
            } else if matches!(
                m.text.as_str(),
                "default" | "declare" | "abstract" | "readonly" | "static" | "override"
            ) {
                cursor.next_token();
            } else if m.is_ident("private") {
                member_vis = Visibility::Private;
                cursor.next_token();
            } else if m.is_ident("protected") {
                member_vis = Visibility::Protected;
                cursor.next_token();
            } else if m.is_ident("public") {
                member_vis = Visibility::Public;
                cursor.next_token();
            } else {
                break;
            }
        }

        let Some(kw) = cursor.peek() else { break };
        let top_vis = if scopes.is_empty() {
            if is_exported { Visibility::Public } else { Visibility::Private }
        } else {
            member_vis
        };

        if matches!(kw.text.as_str(), "class" | "interface" | "enum" | "namespace" | "module") {
            let kind = match kw.text.as_str() {
                "class" => SymbolKind::Class,
                "interface" => SymbolKind::Interface,
                "enum" => SymbolKind::Enum,
                _ => SymbolKind::Namespace,
            };
            cursor.next_token();
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let qname = ts_qualify(&scopes, &name);
                let sel_span = name_tok.span(&index, source);
                let _ = cursor.skip_angle_generics();
                let mut sig_end = sel_span.end_byte;
                let mut clause = RefKind::TypeRef;
                while let Some(ht) = cursor.peek() {
                    if ht.kind == TokenKind::LBrace {
                        sig_end = ht.start_byte;
                        break;
                    }
                    if ht.is_ident("extends") {
                        clause = RefKind::Inherit;
                    } else if ht.is_ident("implements") {
                        clause = RefKind::Implement;
                    } else if ht.kind == TokenKind::Ident && !is_ts_ignorable(&ht.text) {
                        references.push(SymbolRef::new(
                            file_path,
                            ht.text.clone(),
                            clause,
                            ht.span(&index, source),
                            scopes.last().map(|s| s.id),
                        ));
                    }
                    sig_end = ht.end_byte;
                    cursor.next_token();
                }

                let full_end = cursor.find_matching_brace_end().unwrap_or(sig_end);
                let def = SymbolDef::new(
                    file_path,
                    name.clone(),
                    qname,
                    kind,
                    top_vis,
                    index.span(item_start, full_end, source),
                    sel_span,
                    normalize_signature(index.span(item_start, sig_end, source).slice_safe(source)),
                )
                .with_doc(clean_doc_summary(&pending_docs))
                .with_parent(scopes.last().map(|s| s.id))
                .with_attrs(std::mem::take(&mut pending_decorators));
                let id = def.id;
                definitions.push(def);
                pending_docs.clear();
                if cursor.eat_kind(TokenKind::LBrace).is_some() {
                    brace_depth += 1;
                    scopes.push(TsScope { name, id, kind, brace_depth });
                }
                continue;
            }
        }

        if kw.is_ident("type") && cursor.peek_n(1).is_some_and(|n| n.kind == TokenKind::Ident) {
            cursor.next_token();
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let qname = ts_qualify(&scopes, &name);
                let sel_span = name_tok.span(&index, source);
                let _ = cursor.skip_angle_generics();
                let mut end_byte = sel_span.end_byte;
                if cursor.eat_kind(TokenKind::Assign).is_some() {
                    let mut d = 0usize;
                    while let Some(tt) = cursor.peek() {
                        if tt.kind == TokenKind::Semicolon && d == 0 {
                            end_byte = tt.end_byte;
                            cursor.next_token();
                            break;
                        }
                        match tt.kind {
                            TokenKind::LBrace | TokenKind::LParen | TokenKind::LBracket => d += 1,
                            TokenKind::RBrace | TokenKind::RParen | TokenKind::RBracket => {
                                d = d.saturating_sub(1);
                                if d == 0 && tt.kind == TokenKind::RBrace {
                                    end_byte = tt.end_byte;
                                    cursor.next_token();
                                    break;
                                }
                            }
                            TokenKind::Ident if !is_ts_ignorable(&tt.text) => {
                                references.push(SymbolRef::new(
                                    file_path,
                                    tt.text.clone(),
                                    RefKind::TypeRef,
                                    tt.span(&index, source),
                                    scopes.last().map(|s| s.id),
                                ));
                            }
                            _ => {}
                        }
                        end_byte = tt.end_byte;
                        cursor.next_token();
                    }
                }
                let span = index.span(item_start, end_byte, source);
                definitions.push(
                    SymbolDef::new(
                        file_path,
                        name,
                        qname,
                        SymbolKind::TypeAlias,
                        top_vis,
                        span,
                        sel_span,
                        normalize_signature(span.slice_safe(source)),
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(scopes.last().map(|s| s.id))
                    .with_attrs(std::mem::take(&mut pending_decorators)),
                );
                pending_docs.clear();
                continue;
            }
        }

        if kw.is_ident("function")
            || (kw.is_ident("async") && cursor.peek_n(1).is_some_and(|n| n.is_ident("function")))
        {
            let _ = cursor.eat_ident("async");
            cursor.next_token();
            let _ = cursor.eat_kind(TokenKind::Star);
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                parse_ts_callable(
                    &mut cursor,
                    name_tok.clone(),
                    SymbolKind::Function,
                    top_vis,
                    item_start,
                    file_path,
                    &index,
                    source,
                    &scopes,
                    &mut pending_docs,
                    &mut pending_decorators,
                    &mut definitions,
                    &mut references,
                );
                continue;
            }
        }

        if let Some(enclosing) = scopes.last().cloned()
            && matches!(enclosing.kind, SymbolKind::Class | SymbolKind::Interface)
        {
            if matches!(kw.text.as_str(), "async" | "get" | "set")
                && cursor.peek_n(1).is_some_and(|n| n.kind == TokenKind::Ident)
            {
                cursor.next_token();
            }
            if let Some(member_tok) = cursor.peek()
                && member_tok.kind == TokenKind::Ident
            {
                let m_tok = member_tok.clone();
                let next_k = cursor.peek_n(1).map(|t| t.kind);
                if matches!(next_k, Some(TokenKind::LParen | TokenKind::LAngle)) {
                    cursor.next_token();
                    let kind = if m_tok.text == "constructor" { SymbolKind::Constructor } else { SymbolKind::Method };
                    parse_ts_callable(
                        &mut cursor,
                        m_tok,
                        kind,
                        top_vis,
                        item_start,
                        file_path,
                        &index,
                        source,
                        &scopes,
                        &mut pending_docs,
                        &mut pending_decorators,
                        &mut definitions,
                        &mut references,
                    );
                    continue;
                } else if matches!(
                    next_k,
                    Some(TokenKind::Colon | TokenKind::Question | TokenKind::Assign | TokenKind::Semicolon)
                ) {
                    cursor.next_token();
                    let _ = cursor.eat_kind(TokenKind::Question);
                    let mut end_b = m_tok.end_byte;
                    while let Some(ft) = cursor.peek() {
                        if matches!(ft.kind, TokenKind::Semicolon | TokenKind::RBrace) {
                            if ft.kind == TokenKind::Semicolon {
                                end_b = ft.end_byte;
                                cursor.next_token();
                            }
                            break;
                        }
                        if ft.kind == TokenKind::Ident && !is_ts_ignorable(&ft.text) {
                            references.push(SymbolRef::new(
                                file_path,
                                ft.text.clone(),
                                RefKind::TypeRef,
                                ft.span(&index, source),
                                Some(enclosing.id),
                            ));
                        }
                        end_b = ft.end_byte;
                        cursor.next_token();
                    }
                    let qname = ts_qualify(&scopes, &m_tok.text);
                    let span = index.span(item_start, end_b, source);
                    let sel_span = m_tok.span(&index, source);
                    definitions.push(
                        SymbolDef::new(
                            file_path,
                            m_tok.text,
                            qname,
                            SymbolKind::Property,
                            top_vis,
                            span,
                            sel_span,
                            normalize_signature(span.slice_safe(source)),
                        )
                        .with_doc(clean_doc_summary(&pending_docs))
                        .with_parent(Some(enclosing.id))
                        .with_attrs(std::mem::take(&mut pending_decorators)),
                    );
                    pending_docs.clear();
                    continue;
                }
            }
        }

        if scopes.is_empty() && matches!(kw.text.as_str(), "const" | "let" | "var") {
            let is_const = kw.is_ident("const");
            cursor.next_token();
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let sel_span = name_tok.span(&index, source);
                let mut type_ann = None;
                if cursor.eat_kind(TokenKind::Colon).is_some() {
                    let t_start = cursor.peek().map_or(sel_span.end_byte, |t| t.start_byte);
                    let mut t_end = t_start;
                    while let Some(tt) = cursor.peek() {
                        if matches!(tt.kind, TokenKind::Assign | TokenKind::Semicolon) {
                            break;
                        }
                        if tt.kind == TokenKind::Ident && !is_ts_ignorable(&tt.text) {
                            references.push(SymbolRef::new(
                                file_path,
                                tt.text.clone(),
                                RefKind::TypeRef,
                                tt.span(&index, source),
                                None,
                            ));
                        }
                        t_end = tt.end_byte;
                        cursor.next_token();
                    }
                    if t_end > t_start {
                        type_ann = Some(normalize_signature(index.span(t_start, t_end, source).slice_safe(source)));
                    }
                }
                if cursor.eat_kind(TokenKind::Assign).is_some() {
                    if cursor.peek().is_some_and(|t| t.is_ident("require"))
                        && cursor.peek_n(1).is_some_and(|t| t.kind == TokenKind::LParen)
                        && cursor.peek_n(2).is_some_and(|t| t.kind == TokenKind::StringLit)
                    {
                        cursor.next_token();
                        cursor.next_token();
                        if let Some(spec) = cursor.eat_kind(TokenKind::StringLit) {
                            let _ = cursor.eat_kind(TokenKind::RParen);
                            let end_b = cursor.eat_kind(TokenKind::Semicolon).map_or(spec.end_byte, |s| s.end_byte);
                            let raw_mod = spec.text.trim_matches(['"', '\'', '`']);
                            imports.push(build_js_import_decl(
                                raw_mod,
                                Vec::new(),
                                Some(name),
                                false,
                                index.span(item_start, end_b, source),
                            ));
                            pending_docs.clear();
                            continue;
                        }
                    }

                    let rhs_idx = cursor.index();
                    let is_arrow = detect_arrow_fn(&cursor);
                    let kind = if is_arrow {
                        SymbolKind::Function
                    } else if is_const {
                        SymbolKind::Constant
                    } else {
                        SymbolKind::Variable
                    };
                    let id = SymbolId::derive(file_path, &name, kind, index.line_col(item_start, source).line);
                    let mut sig_end = sel_span.end_byte;
                    let mut params = Vec::new();
                    if is_arrow {
                        let _ = cursor.eat_ident("async");
                        let _ = cursor.skip_angle_generics();
                        params = parse_ts_params(&mut cursor, &index, source, file_path, &mut sig_end, &mut references);
                    } else {
                        cursor.set_index(rhs_idx);
                    }
                    let full_end = scan_ts_expr_refs(&mut cursor, &index, source, file_path, Some(id), &mut references)
                        .unwrap_or(sig_end);
                    let sig = if is_arrow {
                        normalize_signature(
                            index.span(item_start, sig_end.max(sel_span.end_byte), source).slice_safe(source),
                        )
                    } else {
                        format!(
                            "{} {}{}",
                            if is_const { "const" } else { "let" },
                            name,
                            type_ann.as_deref().map_or_else(String::new, |t| format!(": {t}"))
                        )
                    };
                    definitions.push(
                        SymbolDef::new(
                            file_path,
                            name.clone(),
                            name,
                            kind,
                            top_vis,
                            index.span(item_start, full_end, source),
                            sel_span,
                            sig,
                        )
                        .with_doc(clean_doc_summary(&pending_docs))
                        .with_callable(params, type_ann)
                        .with_attrs(std::mem::take(&mut pending_decorators)),
                    );
                    pending_docs.clear();
                    continue;
                }
            }
        }

        pending_docs.clear();
        pending_decorators.clear();
        cursor.next_token();
    }

    FileOutline::new(file_path, language, source, index.line_count(), imports, definitions, references)
}

#[allow(clippy::too_many_arguments)]
fn parse_ts_callable(
    cursor: &mut TokenCursor<'_>,
    name_tok: LexToken,
    kind: SymbolKind,
    visibility: Visibility,
    item_start: usize,
    file_path: &str,
    index: &LineIndex,
    source: &str,
    scopes: &[TsScope],
    pending_docs: &mut Vec<String>,
    pending_decorators: &mut Vec<String>,
    definitions: &mut Vec<SymbolDef>,
    references: &mut Vec<SymbolRef>,
) {
    let name = name_tok.text.clone();
    let qname = ts_qualify(scopes, &name);
    let sel_span = name_tok.span(index, source);
    let _ = cursor.skip_angle_generics();
    let mut sig_end = sel_span.end_byte;
    let params = parse_ts_params(cursor, index, source, file_path, &mut sig_end, references);
    let mut return_type = None;
    if cursor.eat_kind(TokenKind::Colon).is_some() {
        let rt_start = cursor.peek().map_or(sig_end, |t| t.start_byte);
        let mut rt_end = rt_start;
        while let Some(rt) = cursor.peek() {
            if matches!(rt.kind, TokenKind::LBrace | TokenKind::Semicolon) {
                break;
            }
            if rt.kind == TokenKind::Ident && !is_ts_ignorable(&rt.text) {
                references.push(SymbolRef::new(
                    file_path,
                    rt.text.clone(),
                    RefKind::TypeRef,
                    rt.span(index, source),
                    scopes.last().map(|s| s.id),
                ));
            }
            rt_end = rt.end_byte;
            sig_end = rt_end;
            cursor.next_token();
        }
        if rt_end > rt_start {
            return_type = Some(normalize_signature(index.span(rt_start, rt_end, source).slice_safe(source)));
        }
    }
    let sig = normalize_signature(index.span(item_start, sig_end, source).slice_safe(source));
    let id = SymbolId::derive(file_path, &qname, kind, index.line_col(item_start, source).line);
    let full_end = if cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace) {
        scan_ts_block_refs(cursor, index, source, file_path, Some(id), references).unwrap_or(sig_end)
    } else {
        cursor.eat_kind(TokenKind::Semicolon).map_or(sig_end, |s| s.end_byte)
    };
    definitions.push(
        SymbolDef::new(
            file_path,
            name,
            qname,
            kind,
            visibility,
            index.span(item_start, full_end, source),
            sel_span,
            sig,
        )
        .with_doc(clean_doc_summary(pending_docs))
        .with_parent(scopes.last().map(|s| s.id))
        .with_callable(params, return_type)
        .with_attrs(std::mem::take(pending_decorators)),
    );
    pending_docs.clear();
}

fn ts_qualify(scopes: &[TsScope], name: &str) -> String {
    if scopes.is_empty() {
        name.to_string()
    } else {
        let mut s = String::new();
        for sc in scopes {
            s.push_str(&sc.name);
            s.push('.');
        }
        s.push_str(name);
        s
    }
}
