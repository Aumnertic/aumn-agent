use crate::code_intel::lexer::{
    LexToken, SourceScanner, TokenCursor, TokenKind, clean_doc_summary, normalize_signature,
};
use crate::code_intel::types::{
    FileOutline, ImportDecl, Language, LineIndex, ParamSpec, RefKind, SymbolDef, SymbolId,
    SymbolKind, SymbolRef, Visibility,
};

const CPP_IGNORABLE: &[&str] = &[
    "alignas", "alignof", "auto", "bool", "break", "case", "catch", "char", "char8_t", "char16_t",
    "char32_t", "class", "concept", "const", "consteval", "constexpr", "constinit", "const_cast",
    "continue", "co_await", "co_return", "co_yield", "decltype", "default", "delete", "do",
    "double", "dynamic_cast", "else", "enum", "explicit", "export", "extern", "false", "final",
    "float", "for", "friend", "goto", "if", "inline", "int", "long", "mutable", "namespace", "new",
    "noexcept", "nullptr", "operator", "override", "private", "protected", "public", "register",
    "reinterpret_cast", "requires", "return", "short", "signed", "sizeof", "static",
    "static_assert", "static_cast", "struct", "switch", "template", "this", "thread_local",
    "throw", "true", "try", "typedef", "typeid", "typename", "union", "unsigned", "using",
    "virtual", "void", "volatile", "wchar_t", "while", "size_t", "ssize_t", "uint8_t", "uint16_t",
    "uint32_t", "uint64_t", "int8_t", "int16_t", "int32_t", "int64_t", "std", "string", "vector",
];

#[derive(Clone)]
struct CppScope {
    name: String,
    id: SymbolId,
    kind: SymbolKind,
    brace_depth: usize,
    current_access: Visibility,
}

pub fn extract_c_cpp_outline(file_path: &str, source: &str, language: Language) -> FileOutline {
    let index = LineIndex::new(source);
    let tokens = SourceScanner::tokenize_all(source, language);
    let mut cursor = TokenCursor::new(&tokens, true);

    let mut imports = Vec::new();
    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references = Vec::new();
    let mut scopes: Vec<CppScope> = Vec::new();
    let mut pending_docs: Vec<String> = Vec::new();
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
            TokenKind::Directive => {
                parse_cpp_directive(tok, file_path, &index, source, &mut imports, &mut definitions);
                pending_docs.clear();
                cursor.next_token();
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

        if matches!(tok.text.as_str(), "public" | "protected" | "private")
            && cursor.peek_n(1).is_some_and(|n| n.kind == TokenKind::Colon)
        {
            let access = match tok.text.as_str() {
                "public" => Visibility::Public,
                "protected" => Visibility::Protected,
                _ => Visibility::Private,
            };
            cursor.next_token();
            cursor.next_token();
            if let Some(top) = scopes.last_mut() {
                top.current_access = access;
            }
            continue;
        }

        let item_start = tok.start_byte;
        if tok.is_ident("template") {
            cursor.next_token();
            let _ = cursor.skip_angle_generics();
        }
        let Some(kw) = cursor.peek() else { break };

        if kw.is_ident("namespace") {
            cursor.next_token();
            let mut ns_parts = Vec::new();
            let mut sel_span = kw.span(&index, source);
            while let Some(nt) = cursor.peek() {
                if nt.kind == TokenKind::Ident {
                    sel_span = nt.span(&index, source);
                    ns_parts.push(nt.text.clone());
                    cursor.next_token();
                } else if nt.kind == TokenKind::DoubleColon {
                    cursor.next_token();
                } else {
                    break;
                }
            }
            if !ns_parts.is_empty() && cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace) {
                let ns_name = ns_parts.join("::");
                let qname = cpp_qualify(&scopes, &ns_name);
                let full_end = cursor.find_matching_brace_end().unwrap_or(sel_span.end_byte);
                let def = SymbolDef::new(
                    file_path, ns_name.clone(), qname, SymbolKind::Namespace, Visibility::Public,
                    index.span(item_start, full_end, source), sel_span, format!("namespace {ns_name}"),
                )
                .with_doc(clean_doc_summary(&pending_docs))
                .with_parent(scopes.last().map(|s| s.id));
                let id = def.id;
                definitions.push(def);
                pending_docs.clear();
                cursor.eat_kind(TokenKind::LBrace);
                brace_depth += 1;
                scopes.push(CppScope {
                    name: ns_name, id, kind: SymbolKind::Namespace, brace_depth, current_access: Visibility::Public,
                });
                continue;
            }
        }

        if kw.is_ident("using") {
            cursor.next_token();
            let _ = cursor.eat_ident("namespace");
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let sel_span = name_tok.span(&index, source);
                if cursor.eat_kind(TokenKind::Assign).is_some() {
                    let mut end_b = sel_span.end_byte;
                    while let Some(ut) = cursor.next_token() {
                        end_b = ut.end_byte;
                        if ut.kind == TokenKind::Semicolon {
                            break;
                        }
                        if ut.kind == TokenKind::Ident && !CPP_IGNORABLE.contains(&ut.text.as_str()) {
                            references.push(SymbolRef::new(
                                file_path, ut.text.clone(), RefKind::TypeRef, ut.span(&index, source), scopes.last().map(|s| s.id),
                            ));
                        }
                    }
                    let qname = cpp_qualify(&scopes, &name_tok.text);
                    let span = index.span(item_start, end_b, source);
                    definitions.push(
                        SymbolDef::new(
                            file_path, name_tok.text.clone(), qname, SymbolKind::TypeAlias,
                            current_cpp_vis(&scopes), span, sel_span, normalize_signature(span.slice_safe(source)),
                        )
                        .with_doc(clean_doc_summary(&pending_docs))
                        .with_parent(scopes.last().map(|s| s.id)),
                    );
                    pending_docs.clear();
                    continue;
                }
            }
        }

        if kw.is_ident("typedef") {
            cursor.next_token();
            let mut last_ident: Option<LexToken> = None;
            let mut end_b = item_start;
            while let Some(tt) = cursor.peek() {
                end_b = tt.end_byte;
                if tt.kind == TokenKind::Semicolon {
                    cursor.next_token();
                    break;
                }
                if tt.kind == TokenKind::LBrace {
                    if let Some(c) = cursor.skip_balanced(TokenKind::LBrace, TokenKind::RBrace) {
                        end_b = c.end_byte;
                    }
                    continue;
                }
                if tt.kind == TokenKind::Ident {
                    last_ident = Some(tt.clone());
                }
                cursor.next_token();
            }
            if let Some(alias_tok) = last_ident {
                let qname = cpp_qualify(&scopes, &alias_tok.text);
                let span = index.span(item_start, end_b, source);
                definitions.push(
                    SymbolDef::new(
                        file_path, alias_tok.text.clone(), qname, SymbolKind::TypeAlias, Visibility::Public,
                        span, alias_tok.span(&index, source), normalize_signature(span.slice_safe(source)),
                    )
                    .with_doc(clean_doc_summary(&pending_docs)),
                );
            }
            pending_docs.clear();
            continue;
        }

        if matches!(kw.text.as_str(), "class" | "struct" | "union" | "enum") {
            let kw_text = kw.text.clone();
            cursor.next_token();
            if kw_text == "enum" {
                let _ = cursor.eat_ident("class");
                let _ = cursor.eat_ident("struct");
            }
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let kind = match kw_text.as_str() {
                    "class" => SymbolKind::Class,
                    "struct" => SymbolKind::Struct,
                    "union" => SymbolKind::Union,
                    _ => SymbolKind::Enum,
                };
                let sel_span = name_tok.span(&index, source);
                let mut sig_end = sel_span.end_byte;
                if cursor.eat_kind(TokenKind::Colon).is_some() {
                    while let Some(bt) = cursor.peek() {
                        if matches!(bt.kind, TokenKind::LBrace | TokenKind::Semicolon) {
                            sig_end = bt.start_byte;
                            break;
                        }
                        if bt.kind == TokenKind::Ident && !CPP_IGNORABLE.contains(&bt.text.as_str()) {
                            references.push(SymbolRef::new(
                                file_path, bt.text.clone(), RefKind::Inherit, bt.span(&index, source), scopes.last().map(|s| s.id),
                            ));
                        }
                        sig_end = bt.end_byte;
                        cursor.next_token();
                    }
                }
                if cursor.eat_kind(TokenKind::Semicolon).is_some() {
                    pending_docs.clear();
                    continue;
                }
                if cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace) {
                    let qname = cpp_qualify(&scopes, &name);
                    let full_end = cursor.find_matching_brace_end().unwrap_or(sig_end);
                    let def = SymbolDef::new(
                        file_path, name.clone(), qname, kind, current_cpp_vis(&scopes),
                        index.span(item_start, full_end, source), sel_span,
                        normalize_signature(index.span(item_start, sig_end, source).slice_safe(source)),
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(scopes.last().map(|s| s.id));
                    let id = def.id;
                    definitions.push(def);
                    pending_docs.clear();
                    cursor.eat_kind(TokenKind::LBrace);
                    brace_depth += 1;
                    let current_access = if kind == SymbolKind::Class { Visibility::Private } else { Visibility::Public };
                    scopes.push(CppScope { name, id, kind, brace_depth, current_access });
                    continue;
                }
            }
        }

        if let Some(parsed) = try_parse_cpp_callable(
            &mut cursor, item_start, file_path, &index, source, &scopes, &pending_docs, &mut references,
        ) {
            definitions.push(parsed);
            pending_docs.clear();
            continue;
        }

        pending_docs.clear();
        cursor.next_token();
    }

    FileOutline::new(file_path, language, source, index.line_count(), imports, definitions, references)
}

fn parse_cpp_directive(
    tok: &LexToken,
    file_path: &str,
    index: &LineIndex,
    source: &str,
    imports: &mut Vec<ImportDecl>,
    definitions: &mut Vec<SymbolDef>,
) {
    let body = tok.text.trim_start_matches('#').trim();
    if let Some(rest) = body.strip_prefix("include") {
        let spec = rest.trim();
        let is_relative = spec.starts_with('"');
        let cleaned = spec.trim_start_matches(['"', '<']).split(['"', '>']).next().unwrap_or("").trim();
        if !cleaned.is_empty() {
            let segs: Vec<String> = cleaned.split('/').filter(|s| !s.is_empty() && *s != ".").map(str::to_string).collect();
            let relative_up = segs.iter().take_while(|s| s.as_str() == "..").count();
            imports.push(ImportDecl {
                raw_specifier: cleaned.to_string(),
                module_path: segs.into_iter().filter(|s| s != "..").collect(),
                items: Vec::new(),
                namespace_alias: None,
                is_wildcard: false,
                is_relative,
                relative_up,
                span: tok.span(index, source),
            });
        }
    } else if let Some(rest) = body.strip_prefix("define") {
        let trimmed = rest.trim_start();
        let name: String = trimmed.chars().take_while(|c| c.is_ascii_alphanumeric() || *c == '_').collect();
        if !name.is_empty() {
            let span = tok.span(index, source);
            let kind = if trimmed[name.len()..].starts_with('(') { SymbolKind::Macro } else { SymbolKind::Constant };
            definitions.push(SymbolDef::new(
                file_path, name.clone(), name.clone(), kind, Visibility::Public, span, span, format!("#define {name}"),
            ));
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn try_parse_cpp_callable(
    cursor: &mut TokenCursor<'_>,
    item_start: usize,
    file_path: &str,
    index: &LineIndex,
    source: &str,
    scopes: &[CppScope],
    pending_docs: &[String],
    references: &mut Vec<SymbolRef>,
) -> Option<SymbolDef> {
    let saved = cursor.index();
    let mut is_static = false;
    while let Some(m) = cursor.peek() {
        if m.is_ident("static") {
            is_static = true;
            cursor.next_token();
        } else if matches!(m.text.as_str(), "inline" | "virtual" | "explicit" | "constexpr" | "extern" | "friend") {
            cursor.next_token();
        } else {
            break;
        }
    }

    let mut head_tokens: Vec<LexToken> = Vec::new();
    let mut is_destructor = false;
    while let Some(t) = cursor.peek() {
        if t.kind == TokenKind::LParen {
            break;
        }
        if matches!(t.kind, TokenKind::Semicolon | TokenKind::LBrace | TokenKind::RBrace | TokenKind::Assign) {
            cursor.set_index(saved);
            return None;
        }
        if t.kind == TokenKind::LAngle {
            let _ = cursor.skip_angle_generics();
            continue;
        }
        if t.kind == TokenKind::Tilde {
            is_destructor = true;
            cursor.next_token();
            continue;
        }
        head_tokens.push(t.clone());
        cursor.next_token();
    }

    let name_tok = head_tokens.iter().rev().find(|t| t.kind == TokenKind::Ident)?.clone();
    if matches!(name_tok.text.as_str(), "if" | "while" | "for" | "switch" | "catch" | "return" | "sizeof") {
        cursor.set_index(saved);
        return None;
    }

    let mut out_of_line_class: Option<String> = None;
    if let Some(pos) = head_tokens.iter().rposition(|t| t.start_byte == name_tok.start_byte)
        && pos >= 2
        && head_tokens[pos - 1].kind == TokenKind::DoubleColon
        && head_tokens[pos - 2].kind == TokenKind::Ident
    {
        out_of_line_class = Some(head_tokens[pos - 2].text.clone());
    }

    let mut sig_end = name_tok.end_byte;
    let params = parse_cpp_params(cursor, index, source, file_path, &mut sig_end, references);
    while let Some(post) = cursor.peek() {
        if matches!(post.kind, TokenKind::LBrace | TokenKind::Semicolon) {
            break;
        }
        sig_end = post.end_byte;
        cursor.next_token();
    }

    let has_body = cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace);
    let has_semi = cursor.peek().is_some_and(|t| t.kind == TokenKind::Semicolon);
    if !has_body && !has_semi {
        cursor.set_index(saved);
        return None;
    }

    let raw_name = if is_destructor { format!("~{}", name_tok.text) } else { name_tok.text.clone() };
    let in_class_scope = scopes.last().is_some_and(|s| matches!(s.kind, SymbolKind::Class | SymbolKind::Struct));
    let enclosing_class = out_of_line_class.clone().or_else(|| {
        scopes.last().filter(|s| matches!(s.kind, SymbolKind::Class | SymbolKind::Struct)).map(|s| s.name.clone())
    });

    let kind = if enclosing_class.as_deref() == Some(name_tok.text.as_str()) {
        SymbolKind::Constructor
    } else if in_class_scope || out_of_line_class.is_some() {
        SymbolKind::Method
    } else {
        SymbolKind::Function
    };
    let qname = out_of_line_class.map_or_else(|| cpp_qualify(scopes, &raw_name), |cls| format!("{cls}::{raw_name}"));
    let return_type = head_tokens
        .first()
        .filter(|f| f.start_byte < name_tok.start_byte)
        .map(|f| f.text.clone())
        .filter(|t| Some(t.as_str()) != enclosing_class.as_deref());

    let id = SymbolId::derive(file_path, &qname, kind, index.line_col(item_start, source).line);
    let full_end = if has_body {
        scan_cpp_body_refs(cursor, index, source, file_path, Some(id), references).unwrap_or(sig_end)
    } else {
        cursor.eat_kind(TokenKind::Semicolon).map_or(sig_end, |s| s.end_byte)
    };
    let vis = if in_class_scope {
        current_cpp_vis(scopes)
    } else if is_static {
        Visibility::Private
    } else {
        Visibility::Public
    };

    Some(
        SymbolDef::new(
            file_path, raw_name, qname, kind, vis,
            index.span(item_start, full_end, source), name_tok.span(index, source),
            normalize_signature(index.span(item_start, sig_end, source).slice_safe(source)),
        )
        .with_doc(clean_doc_summary(pending_docs))
        .with_parent(scopes.last().map(|s| s.id))
        .with_callable(params, return_type),
    )
}

fn parse_cpp_params(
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
            TokenKind::LParen => {
                depth += 1;
                chunk.push(tok.clone());
            }
            TokenKind::RParen => {
                depth -= 1;
                if depth == 0 {
                    if let Some(p) = build_cpp_param(&chunk, index, source, file_path, references) {
                        params.push(p);
                    }
                    break;
                }
                chunk.push(tok.clone());
            }
            TokenKind::Comma if depth == 1 => {
                if let Some(p) = build_cpp_param(&chunk, index, source, file_path, references) {
                    params.push(p);
                }
                chunk.clear();
            }
            _ => chunk.push(tok.clone()),
        }
    }
    params
}

fn build_cpp_param(
    chunk: &[LexToken],
    index: &LineIndex,
    source: &str,
    file_path: &str,
    references: &mut Vec<SymbolRef>,
) -> Option<ParamSpec> {
    if chunk.is_empty() || (chunk.len() == 1 && chunk[0].is_ident("void")) {
        return None;
    }
    if chunk.len() == 1 && chunk[0].kind == TokenKind::Ellipsis {
        return Some(ParamSpec { name: "...".to_string(), type_annotation: None, default_value: None, is_variadic: true });
    }
    let eq_pos = chunk.iter().position(|t| t.kind == TokenKind::Assign);
    let decl_slice = &chunk[..eq_pos.unwrap_or(chunk.len())];
    let idents: Vec<&LexToken> = decl_slice.iter().filter(|t| t.kind == TokenKind::Ident).collect();
    for t in &idents {
        if !CPP_IGNORABLE.contains(&t.text.as_str()) && Some(*t) != idents.last().copied() {
            references.push(SymbolRef::new(file_path, t.text.clone(), RefKind::TypeRef, t.span(index, source), None));
        }
    }
    let name = idents.last().filter(|_| idents.len() >= 2).map_or_else(|| "_".to_string(), |t| t.text.clone());
    let type_end = if idents.len() >= 2 { decl_slice.len().saturating_sub(1) } else { decl_slice.len() };
    let type_annotation = decl_slice[..type_end].first().zip(decl_slice[..type_end].last()).map(|(f, l)| {
        normalize_signature(index.span(f.start_byte, l.end_byte, source).slice_safe(source))
    });
    let default_value = eq_pos.and_then(|ep| {
        let s = &chunk[ep + 1..];
        s.first().zip(s.last()).map(|(f, l)| normalize_signature(index.span(f.start_byte, l.end_byte, source).slice_safe(source)))
    });
    Some(ParamSpec { name, type_annotation, default_value, is_variadic: false })
}

fn scan_cpp_body_refs(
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
    let mut prev_sep = false;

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
            TokenKind::Dot | TokenKind::Arrow | TokenKind::DoubleColon => {
                prev_sep = true;
                continue;
            }
            TokenKind::Ident => {
                if !CPP_IGNORABLE.contains(&tok.text.as_str())
                    && cursor.peek().is_some_and(|n| n.kind == TokenKind::LParen)
                {
                    references.push(
                        SymbolRef::new(file_path, tok.text.clone(), RefKind::Call, tok.span(index, source), enclosing)
                            .with_qualifier(prev_sep.then(|| prev_ident.clone()).flatten()),
                    );
                }
                prev_ident = Some(tok.text.clone());
                prev_sep = false;
                continue;
            }
            _ => {}
        }
        prev_ident = None;
        prev_sep = false;
    }
    Some(end_byte)
}

fn cpp_qualify(scopes: &[CppScope], name: &str) -> String {
    if scopes.is_empty() {
        name.to_string()
    } else {
        let mut s = String::new();
        for sc in scopes {
            s.push_str(&sc.name);
            s.push_str("::");
        }
        s.push_str(name);
        s
    }
}

fn current_cpp_vis(scopes: &[CppScope]) -> Visibility {
    scopes.last().map_or(Visibility::Public, |s| s.current_access)
}
