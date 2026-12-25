use crate::code_intel::extract_go::parse_go_params;
use crate::code_intel::lexer::{
    SourceScanner, TokenCursor, TokenKind, clean_doc_summary, normalize_signature,
};
use crate::code_intel::types::{
    FileOutline, ImportDecl, ImportItem, Language, LineIndex, RefKind, SymbolDef, SymbolId,
    SymbolKind, SymbolRef, Visibility,
};

const JAVA_IGNORABLE: &[&str] = &[
    "abstract", "assert", "boolean", "break", "byte", "case", "catch", "char", "class", "const",
    "continue", "default", "do", "double", "else", "enum", "exports", "extends", "final",
    "finally", "float", "for", "goto", "if", "implements", "import", "instanceof", "int",
    "interface", "long", "module", "native", "new", "null", "package", "permits", "private",
    "protected", "public", "record", "return", "sealed", "short", "static", "strictfp", "super",
    "switch", "synchronized", "this", "throw", "throws", "transient", "true", "false", "try",
    "var", "void", "volatile", "while", "yield", "String", "Object", "Integer", "Long", "Boolean",
    "List", "Map", "Set", "Optional",
];

#[derive(Clone)]
struct JavaScope {
    name: String,
    id: SymbolId,
    brace_depth: usize,
}

pub fn extract_java_outline(file_path: &str, source: &str) -> FileOutline {
    let index = LineIndex::new(source);
    let tokens = SourceScanner::tokenize_all(source, Language::Java);
    let mut cursor = TokenCursor::new(&tokens, true);

    let mut imports = Vec::new();
    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references = Vec::new();
    let mut scopes: Vec<JavaScope> = Vec::new();
    let mut pending_docs: Vec<String> = Vec::new();
    let mut pending_annotations: Vec<String> = Vec::new();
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
            TokenKind::At if cursor.peek_n(1).is_some_and(|n| !n.is_ident("interface")) => {
                let a_start = tok.start_byte;
                cursor.next_token();
                let mut a_end = tok.end_byte;
                if let Some(first_id) = cursor.eat_kind(TokenKind::Ident) {
                    a_end = first_id.end_byte;
                    while cursor.eat_kind(TokenKind::Dot).is_some() {
                        if let Some(seg) = cursor.eat_kind(TokenKind::Ident) {
                            a_end = seg.end_byte;
                        } else {
                            break;
                        }
                    }
                }
                if cursor.peek().is_some_and(|t| t.kind == TokenKind::LParen)
                    && let Some(c) = cursor.skip_balanced(TokenKind::LParen, TokenKind::RParen)
                {
                    a_end = c.end_byte;
                }
                pending_annotations.push(normalize_signature(
                    index.span(a_start, a_end, source).slice_safe(source),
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

        let item_start = tok.start_byte;
        if tok.is_ident("package") {
            cursor.next_token();
            let mut segs = Vec::new();
            let mut end_b = tok.end_byte;
            while let Some(pt) = cursor.next_token() {
                end_b = pt.end_byte;
                if pt.kind == TokenKind::Semicolon {
                    break;
                }
                if pt.kind == TokenKind::Ident {
                    segs.push(pt.text.clone());
                }
            }
            if !segs.is_empty() {
                let pkg = segs.join(".");
                let span = index.span(item_start, end_b, source);
                definitions.push(SymbolDef::new(
                    file_path,
                    pkg.clone(),
                    pkg.clone(),
                    SymbolKind::Package,
                    Visibility::Public,
                    span,
                    span,
                    format!("package {pkg}"),
                ));
            }
            pending_docs.clear();
            continue;
        }

        if tok.is_ident("import") {
            cursor.next_token();
            let _ = cursor.eat_ident("static");
            let mut segs = Vec::new();
            let mut is_wildcard = false;
            let mut end_b = tok.end_byte;
            while let Some(it) = cursor.next_token() {
                end_b = it.end_byte;
                if it.kind == TokenKind::Semicolon {
                    break;
                }
                if it.kind == TokenKind::Star {
                    is_wildcard = true;
                } else if it.kind == TokenKind::Ident {
                    segs.push(it.text.clone());
                }
            }
            let span = index.span(item_start, end_b, source);
            let mut items = Vec::new();
            if !is_wildcard
                && let Some(last) = segs.last().cloned()
            {
                references.push(SymbolRef::new(
                    file_path,
                    last.clone(),
                    RefKind::Import,
                    span,
                    None,
                ));
                items.push(ImportItem {
                    original_name: last,
                    local_alias: None,
                });
            }
            imports.push(ImportDecl {
                raw_specifier: segs.join("."),
                module_path: segs,
                items,
                namespace_alias: None,
                is_wildcard,
                is_relative: false,
                relative_up: 0,
                span,
            });
            pending_docs.clear();
            continue;
        }

        let mut vis = Visibility::PackagePrivate;
        let mut is_static = false;
        let mut is_final = false;
        while let Some(m) = cursor.peek() {
            match m.text.as_str() {
                "public" => {
                    vis = Visibility::Public;
                    cursor.next_token();
                }
                "protected" => {
                    vis = Visibility::Protected;
                    cursor.next_token();
                }
                "private" => {
                    vis = Visibility::Private;
                    cursor.next_token();
                }
                "static" => {
                    is_static = true;
                    cursor.next_token();
                }
                "final" => {
                    is_final = true;
                    cursor.next_token();
                }
                "abstract" | "synchronized" | "default" | "native" | "sealed" | "non" => {
                    cursor.next_token();
                }
                _ => break,
            }
        }
        let _ = cursor.skip_angle_generics();

        let Some(kw) = cursor.peek() else { break };
        let is_at_iface =
            kw.kind == TokenKind::At && cursor.peek_n(1).is_some_and(|n| n.is_ident("interface"));
        if is_at_iface || matches!(kw.text.as_str(), "class" | "interface" | "enum" | "record") {
            if is_at_iface {
                cursor.next_token();
            }
            let kw_tok = cursor.next_token().unwrap();
            let kind = match kw_tok.text.as_str() {
                "interface" => SymbolKind::Interface,
                "enum" => SymbolKind::Enum,
                _ => SymbolKind::Class,
            };
            if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                let name = name_tok.text.clone();
                let qname = java_qualify(&scopes, &name);
                let sel_span = name_tok.span(&index, source);
                let _ = cursor.skip_angle_generics();
                let mut sig_end = sel_span.end_byte;
                if kw_tok.text == "record"
                    && cursor.peek().is_some_and(|t| t.kind == TokenKind::LParen)
                    && let Some(c) = cursor.skip_balanced(TokenKind::LParen, TokenKind::RParen)
                {
                    sig_end = c.end_byte;
                }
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
                    } else if ht.kind == TokenKind::Ident
                        && !JAVA_IGNORABLE.contains(&ht.text.as_str())
                    {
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
                    vis,
                    index.span(item_start, full_end, source),
                    sel_span,
                    normalize_signature(index.span(item_start, sig_end, source).slice_safe(source)),
                )
                .with_doc(clean_doc_summary(&pending_docs))
                .with_parent(scopes.last().map(|s| s.id))
                .with_attrs(std::mem::take(&mut pending_annotations));
                let id = def.id;
                definitions.push(def);
                pending_docs.clear();
                if cursor.eat_kind(TokenKind::LBrace).is_some() {
                    brace_depth += 1;
                    scopes.push(JavaScope {
                        name,
                        id,
                        brace_depth,
                    });
                }
                continue;
            }
        }

        if let Some(enclosing) = scopes.last().cloned()
            && kw.kind == TokenKind::Ident
        {
            if kw.text == enclosing.name
                && cursor.peek_n(1).is_some_and(|n| n.kind == TokenKind::LParen)
            {
                let ctor_tok = cursor.next_token().unwrap().clone();
                let mut sig_end = ctor_tok.end_byte;
                let params = parse_go_params(
                    &mut cursor,
                    &index,
                    source,
                    file_path,
                    &mut sig_end,
                    &mut references,
                );
                while cursor
                    .peek()
                    .is_some_and(|t| !matches!(t.kind, TokenKind::LBrace | TokenKind::Semicolon))
                {
                    sig_end = cursor.next_token().unwrap().end_byte;
                }
                let qname = java_qualify(&scopes, &ctor_tok.text);
                let id = SymbolId::derive(file_path, &qname, SymbolKind::Constructor, ctor_tok.line);
                let full_end = scan_java_body_refs(
                    &mut cursor,
                    &index,
                    source,
                    file_path,
                    Some(id),
                    &mut references,
                )
                .unwrap_or(sig_end);
                definitions.push(
                    SymbolDef::new(
                        file_path,
                        ctor_tok.text.clone(),
                        qname,
                        SymbolKind::Constructor,
                        vis,
                        index.span(item_start, full_end, source),
                        ctor_tok.span(&index, source),
                        normalize_signature(
                            index.span(item_start, sig_end, source).slice_safe(source),
                        ),
                    )
                    .with_doc(clean_doc_summary(&pending_docs))
                    .with_parent(Some(enclosing.id))
                    .with_callable(params, None)
                    .with_attrs(std::mem::take(&mut pending_annotations)),
                );
                pending_docs.clear();
                continue;
            }

            let ty_tok = cursor.next_token().unwrap().clone();
            if !JAVA_IGNORABLE.contains(&ty_tok.text.as_str()) {
                references.push(SymbolRef::new(
                    file_path,
                    ty_tok.text.clone(),
                    RefKind::TypeRef,
                    ty_tok.span(&index, source),
                    Some(enclosing.id),
                ));
            }
            let _ = cursor.skip_angle_generics();
            while cursor.peek().is_some_and(|t| t.kind == TokenKind::LBracket) {
                let _ = cursor.skip_balanced(TokenKind::LBracket, TokenKind::RBracket);
            }

            if let Some(member_tok) = cursor.eat_kind(TokenKind::Ident) {
                let m_name = member_tok.text.clone();
                let sel_span = member_tok.span(&index, source);
                let qname = java_qualify(&scopes, &m_name);
                if cursor.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
                    let mut sig_end = sel_span.end_byte;
                    let params = parse_go_params(
                        &mut cursor,
                        &index,
                        source,
                        file_path,
                        &mut sig_end,
                        &mut references,
                    );
                    while cursor
                        .peek()
                        .is_some_and(|t| !matches!(t.kind, TokenKind::LBrace | TokenKind::Semicolon))
                    {
                        sig_end = cursor.next_token().unwrap().end_byte;
                    }
                    let id =
                        SymbolId::derive(file_path, &qname, SymbolKind::Method, sel_span.start.line);
                    let full_end = if cursor.peek().is_some_and(|t| t.kind == TokenKind::LBrace) {
                        scan_java_body_refs(
                            &mut cursor,
                            &index,
                            source,
                            file_path,
                            Some(id),
                            &mut references,
                        )
                        .unwrap_or(sig_end)
                    } else {
                        cursor
                            .eat_kind(TokenKind::Semicolon)
                            .map_or(sig_end, |s| s.end_byte)
                    };
                    definitions.push(
                        SymbolDef::new(
                            file_path,
                            m_name,
                            qname,
                            SymbolKind::Method,
                            vis,
                            index.span(item_start, full_end, source),
                            sel_span,
                            normalize_signature(
                                index.span(item_start, sig_end, source).slice_safe(source),
                            ),
                        )
                        .with_doc(clean_doc_summary(&pending_docs))
                        .with_parent(Some(enclosing.id))
                        .with_callable(params, Some(ty_tok.text))
                        .with_attrs(std::mem::take(&mut pending_annotations)),
                    );
                    pending_docs.clear();
                    continue;
                } else {
                    let mut end_b = sel_span.end_byte;
                    while let Some(ft) = cursor.next_token() {
                        end_b = ft.end_byte;
                        if ft.kind == TokenKind::Semicolon {
                            break;
                        }
                        if ft.kind == TokenKind::LBrace
                            && let Some(c) = cursor.skip_balanced(TokenKind::LBrace, TokenKind::RBrace)
                        {
                            end_b = c.end_byte;
                        }
                    }
                    let kind = if is_static && is_final {
                        SymbolKind::Constant
                    } else {
                        SymbolKind::Field
                    };
                    let span = index.span(item_start, end_b, source);
                    definitions.push(
                        SymbolDef::new(
                            file_path,
                            m_name,
                            qname,
                            kind,
                            vis,
                            span,
                            sel_span,
                            normalize_signature(span.slice_safe(source)),
                        )
                        .with_doc(clean_doc_summary(&pending_docs))
                        .with_parent(Some(enclosing.id))
                        .with_attrs(std::mem::take(&mut pending_annotations)),
                    );
                    pending_docs.clear();
                    continue;
                }
            }
        }

        pending_docs.clear();
        pending_annotations.clear();
        cursor.next_token();
    }

    FileOutline::new(
        file_path,
        Language::Java,
        source,
        index.line_count(),
        imports,
        definitions,
        references,
    )
}

fn scan_java_body_refs(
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
    let mut prev_was_new = false;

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
                if tok.text == "new" {
                    prev_was_new = true;
                    continue;
                }
                if !JAVA_IGNORABLE.contains(&tok.text.as_str()) {
                    let next_lparen = cursor.peek().is_some_and(|n| n.kind == TokenKind::LParen);
                    if prev_was_new {
                        references.push(SymbolRef::new(
                            file_path,
                            tok.text.clone(),
                            RefKind::TypeRef,
                            tok.span(index, source),
                            enclosing,
                        ));
                    } else if next_lparen {
                        references.push(
                            SymbolRef::new(
                                file_path,
                                tok.text.clone(),
                                RefKind::Call,
                                tok.span(index, source),
                                enclosing,
                            )
                            .with_qualifier(prev_was_dot.then(|| prev_ident.clone()).flatten()),
                        );
                    }
                }
                prev_ident = Some(tok.text.clone());
                prev_was_dot = false;
                prev_was_new = false;
                continue;
            }
            _ => {}
        }
        prev_ident = None;
        prev_was_dot = false;
        prev_was_new = false;
    }
    Some(end_byte)
}

fn java_qualify(scopes: &[JavaScope], name: &str) -> String {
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
