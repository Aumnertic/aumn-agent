use std::collections::HashSet;

use crate::code_intel::lexer::{
    LexToken, SourceScanner, TokenCursor, TokenKind, normalize_signature,
};
use crate::code_intel::types::{
    FileOutline, ImportDecl, ImportItem, Language, LineIndex, ParamSpec, RefKind, SymbolDef,
    SymbolId, SymbolKind, SymbolRef, Visibility,
};

const PY_IGNORABLE: &[&str] = &[
    "False", "None", "True", "and", "as", "assert", "async", "await", "break", "class",
    "continue", "def", "del", "elif", "else", "except", "finally", "for", "from", "global", "if",
    "import", "in", "is", "lambda", "nonlocal", "not", "or", "pass", "raise", "return", "self",
    "cls", "try", "while", "with", "yield", "int", "str", "float", "bool", "bytes", "list", "dict",
    "set", "tuple", "object", "Any", "Optional", "Union", "List", "Dict", "Set", "Tuple",
    "Callable", "Sequence", "Iterable", "len", "print", "range", "enumerate", "zip", "isinstance",
    "super",
];

#[derive(Clone)]
struct PyScope {
    indent: usize,
    id: SymbolId,
    qname: String,
    kind: SymbolKind,
    def_index: usize,
    awaiting_docstring: bool,
}

pub fn extract_python_outline(file_path: &str, source: &str) -> FileOutline {
    let index = LineIndex::new(source);
    let tokens = SourceScanner::tokenize_all(source, Language::Python);
    let mut cursor = TokenCursor::new(&tokens, false);

    let mut imports = Vec::new();
    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references = Vec::new();
    let mut explicit_exports: Option<HashSet<String>> = None;
    let mut scopes: Vec<PyScope> = Vec::new();
    let mut decorators: Vec<String> = Vec::new();
    let mut paren_depth = 0usize;

    while let Some(tok) = cursor.peek() {
        match tok.kind {
            TokenKind::Newline => {
                cursor.next_token();
                continue;
            }
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                paren_depth += 1;
                cursor.next_token();
                continue;
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                paren_depth = paren_depth.saturating_sub(1);
                cursor.next_token();
                continue;
            }
            _ => {}
        }

        if tok.at_line_start && paren_depth == 0 {
            while scopes.last().is_some_and(|top| tok.line_indent <= top.indent) {
                let closed = scopes.pop().unwrap();
                let end_byte = tok.start_byte.saturating_sub(1);
                if let Some(def) = definitions.get_mut(closed.def_index)
                    && end_byte > def.span.end_byte
                {
                    def.span = index.span(def.span.start_byte, end_byte, source);
                }
            }

            if tok.kind == TokenKind::StringLit
                && let Some(top) = scopes.last_mut()
                && top.awaiting_docstring
            {
                top.awaiting_docstring = false;
                if let Some(def) = definitions.get_mut(top.def_index) {
                    def.doc_summary = extract_py_docstring(&tok.text);
                }
                cursor.next_token();
                continue;
            }
            if let Some(top) = scopes.last_mut() {
                top.awaiting_docstring = false;
            }

            if tok.kind == TokenKind::At {
                let dec_start = tok.start_byte;
                let mut dec_end = tok.end_byte;
                cursor.next_token();
                if let Some(first_id) = cursor.peek()
                    && first_id.kind == TokenKind::Ident
                {
                    references.push(SymbolRef::new(
                        file_path,
                        first_id.text.clone(),
                        RefKind::Call,
                        first_id.span(&index, source),
                        scopes.last().map(|s| s.id),
                    ));
                }
                let mut d_paren = 0usize;
                while let Some(dt) = cursor.peek() {
                    if dt.kind == TokenKind::Newline && d_paren == 0 {
                        break;
                    }
                    match dt.kind {
                        TokenKind::LParen | TokenKind::LBracket => d_paren += 1,
                        TokenKind::RParen | TokenKind::RBracket => d_paren = d_paren.saturating_sub(1),
                        _ => {}
                    }
                    dec_end = dt.end_byte;
                    cursor.next_token();
                }
                decorators.push(normalize_signature(
                    index.span(dec_start, dec_end, source).slice_safe(source),
                ));
                continue;
            }

            if tok.is_ident("import") || tok.is_ident("from") {
                decorators.clear();
                parse_py_import(&mut cursor, &index, source, file_path, &mut imports, &mut references);
                continue;
            }

            if tok.is_ident("class") {
                let start_byte = tok.start_byte;
                let indent = tok.line_indent;
                cursor.next_token();
                if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                    let name = name_tok.text.clone();
                    let qname = py_qualify(&scopes, &name);
                    let sel_span = name_tok.span(&index, source);
                    let mut sig_end = sel_span.end_byte;
                    if cursor.eat_kind(TokenKind::LParen).is_some() {
                        let mut depth = 1usize;
                        while let Some(bt) = cursor.next_token() {
                            sig_end = bt.end_byte;
                            match bt.kind {
                                TokenKind::LParen | TokenKind::LBracket => depth += 1,
                                TokenKind::RParen | TokenKind::RBracket => {
                                    depth -= 1;
                                    if depth == 0 {
                                        break;
                                    }
                                }
                                TokenKind::Ident
                                    if !is_py_ignorable(&bt.text) && bt.text != "metaclass" =>
                                {
                                    references.push(SymbolRef::new(
                                        file_path,
                                        bt.text.clone(),
                                        RefKind::Inherit,
                                        bt.span(&index, source),
                                        scopes.last().map(|s| s.id),
                                    ));
                                }
                                _ => {}
                            }
                        }
                    }
                    if let Some(colon) = cursor.eat_kind(TokenKind::Colon) {
                        sig_end = colon.start_byte;
                    }
                    let span = index.span(start_byte, sig_end, source);
                    let def = SymbolDef::new(
                        file_path,
                        name.clone(),
                        qname.clone(),
                        SymbolKind::Class,
                        py_visibility(&name),
                        span,
                        sel_span,
                        normalize_signature(span.slice_safe(source)),
                    )
                    .with_parent(scopes.last().map(|s| s.id))
                    .with_attrs(std::mem::take(&mut decorators));
                    let id = def.id;
                    let def_index = definitions.len();
                    definitions.push(def);
                    scopes.push(PyScope {
                        indent,
                        id,
                        qname,
                        kind: SymbolKind::Class,
                        def_index,
                        awaiting_docstring: true,
                    });
                    continue;
                }
            }

            if tok.is_ident("def")
                || (tok.is_ident("async") && cursor.peek_n(1).is_some_and(|n| n.is_ident("def")))
            {
                let start_byte = tok.start_byte;
                let indent = tok.line_indent;
                let _ = cursor.eat_ident("async");
                cursor.next_token();
                if let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) {
                    let name = name_tok.text.clone();
                    let in_class = scopes.last().is_some_and(|s| s.kind == SymbolKind::Class);
                    let kind = if in_class && name == "__init__" {
                        SymbolKind::Constructor
                    } else if in_class {
                        SymbolKind::Method
                    } else {
                        SymbolKind::Function
                    };
                    let qname = py_qualify(&scopes, &name);
                    let sel_span = name_tok.span(&index, source);
                    let mut sig_end = sel_span.end_byte;
                    let params = parse_py_params(&mut cursor, &index, source, file_path, &mut sig_end, &mut references);
                    let mut return_type = None;
                    if cursor.eat_kind(TokenKind::Arrow).is_some() {
                        let rt_start = cursor.peek().map_or(sig_end, |t| t.start_byte);
                        let mut rt_end = rt_start;
                        let mut r_depth = 0usize;
                        while let Some(rt) = cursor.peek() {
                            if matches!(rt.kind, TokenKind::Colon | TokenKind::Newline) && r_depth == 0 {
                                break;
                            }
                            match rt.kind {
                                TokenKind::LBracket | TokenKind::LParen => r_depth += 1,
                                TokenKind::RBracket | TokenKind::RParen => r_depth = r_depth.saturating_sub(1),
                                TokenKind::Ident if !is_py_ignorable(&rt.text) => {
                                    references.push(SymbolRef::new(
                                        file_path,
                                        rt.text.clone(),
                                        RefKind::TypeRef,
                                        rt.span(&index, source),
                                        scopes.last().map(|s| s.id),
                                    ));
                                }
                                _ => {}
                            }
                            rt_end = rt.end_byte;
                            sig_end = rt_end;
                            cursor.next_token();
                        }
                        if rt_end > rt_start {
                            return_type = Some(normalize_signature(
                                index.span(rt_start, rt_end, source).slice_safe(source),
                            ));
                        }
                    }
                    let _ = cursor.eat_kind(TokenKind::Colon);
                    let span = index.span(start_byte, sig_end, source);
                    let def = SymbolDef::new(
                        file_path,
                        name.clone(),
                        qname.clone(),
                        kind,
                        py_visibility(&name),
                        span,
                        sel_span,
                        normalize_signature(span.slice_safe(source)),
                    )
                    .with_parent(scopes.last().map(|s| s.id))
                    .with_callable(params, return_type)
                    .with_attrs(std::mem::take(&mut decorators));
                    let id = def.id;
                    let def_index = definitions.len();
                    definitions.push(def);
                    scopes.push(PyScope {
                        indent,
                        id,
                        qname,
                        kind,
                        def_index,
                        awaiting_docstring: true,
                    });
                    continue;
                }
            }

            decorators.clear();

            if tok.is_ident("__all__") && cursor.peek_n(1).is_some_and(|n| n.kind == TokenKind::Assign) {
                cursor.next_token();
                cursor.next_token();
                let mut names = HashSet::new();
                if let Some(open) = cursor.peek()
                    && matches!(open.kind, TokenKind::LBracket | TokenKind::LParen)
                {
                    let close_k = if open.kind == TokenKind::LBracket { TokenKind::RBracket } else { TokenKind::RParen };
                    cursor.next_token();
                    while let Some(et) = cursor.next_token() {
                        if et.kind == close_k {
                            break;
                        }
                        if et.kind == TokenKind::StringLit {
                            let s = et.text.trim_matches(['"', '\'']);
                            if !s.is_empty() {
                                names.insert(s.to_string());
                            }
                        }
                    }
                }
                explicit_exports = Some(names);
                continue;
            }

            if tok.kind == TokenKind::Ident
                && !is_py_ignorable(&tok.text)
                && cursor.peek_n(1).is_some_and(|n| matches!(n.kind, TokenKind::Assign | TokenKind::Colon))
            {
                let in_class = scopes.last().is_some_and(|s| s.kind == SymbolKind::Class);
                let is_const = scopes.is_empty()
                    && tok.text.chars().all(|c| !c.is_ascii_lowercase())
                    && tok.text.chars().any(|c| c.is_ascii_uppercase());
                if in_class || is_const {
                    let var_tok = tok.clone();
                    cursor.next_token();
                    let kind = if in_class { SymbolKind::Field } else { SymbolKind::Constant };
                    let mut end_b = var_tok.end_byte;
                    let mut d = 0usize;
                    while let Some(vt) = cursor.peek() {
                        if vt.kind == TokenKind::Newline && d == 0 {
                            break;
                        }
                        match vt.kind {
                            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => d += 1,
                            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => d = d.saturating_sub(1),
                            _ => {}
                        }
                        end_b = vt.end_byte;
                        cursor.next_token();
                    }
                    let qname = py_qualify(&scopes, &var_tok.text);
                    let span = index.span(var_tok.start_byte, end_b, source);
                    definitions.push(
                        SymbolDef::new(
                            file_path,
                            var_tok.text.clone(),
                            qname,
                            kind,
                            py_visibility(&var_tok.text),
                            span,
                            var_tok.span(&index, source),
                            normalize_signature(span.slice_safe(source)),
                        )
                        .with_parent(scopes.last().map(|s| s.id)),
                    );
                    continue;
                }
            }
        }

        if tok.kind == TokenKind::Ident && !is_py_ignorable(&tok.text) {
            let cur_tok = tok.clone();
            cursor.next_token();
            if cursor.peek().is_some_and(|n| n.kind == TokenKind::LParen) {
                references.push(SymbolRef::new(
                    file_path,
                    cur_tok.text.clone(),
                    RefKind::Call,
                    cur_tok.span(&index, source),
                    scopes.last().map(|s| s.id),
                ));
            } else if cursor.eat_kind(TokenKind::Dot).is_some()
                && let Some(member_tok) = cursor.eat_kind(TokenKind::Ident)
            {
                let is_call = cursor.peek().is_some_and(|n| n.kind == TokenKind::LParen);
                references.push(
                    SymbolRef::new(
                        file_path,
                        member_tok.text.clone(),
                        if is_call { RefKind::Call } else { RefKind::FieldAccess },
                        member_tok.span(&index, source),
                        scopes.last().map(|s| s.id),
                    )
                    .with_qualifier(Some(cur_tok.text)),
                );
            }
            continue;
        }
        cursor.next_token();
    }

    for open in scopes {
        if let Some(def) = definitions.get_mut(open.def_index) {
            def.span = index.span(def.span.start_byte, source.len(), source);
        }
    }
    if let Some(exported) = explicit_exports {
        for def in &mut definitions {
            if def.parent_id.is_none() {
                def.visibility = if exported.contains(&def.name) {
                    Visibility::Public
                } else {
                    Visibility::Private
                };
            }
        }
    }

    FileOutline::new(file_path, Language::Python, source, index.line_count(), imports, definitions, references)
}

fn parse_py_import(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    imports: &mut Vec<ImportDecl>,
    references: &mut Vec<SymbolRef>,
) {
    let Some(first) = cursor.next_token() else { return };
    let start_byte = first.start_byte;
    let mut end_byte = first.end_byte;

    if first.is_ident("import") {
        let mut cur_mod = Vec::new();
        let mut alias = None;
        while let Some(tok) = cursor.peek() {
            if tok.kind == TokenKind::Newline {
                break;
            }
            end_byte = tok.end_byte;
            if tok.kind == TokenKind::Comma {
                cursor.next_token();
                if !cur_mod.is_empty() {
                    let span = index.span(start_byte, end_byte, source);
                    imports.push(ImportDecl {
                        raw_specifier: format!("import {}", cur_mod.join(".")),
                        module_path: std::mem::take(&mut cur_mod),
                        items: Vec::new(),
                        namespace_alias: alias.take(),
                        is_wildcard: false,
                        is_relative: false,
                        relative_up: 0,
                        span,
                    });
                }
            } else if tok.is_ident("as") {
                cursor.next_token();
                if let Some(a) = cursor.eat_kind(TokenKind::Ident) {
                    end_byte = a.end_byte;
                    alias = Some(a.text.clone());
                }
            } else {
                if tok.kind == TokenKind::Ident {
                    cur_mod.push(tok.text.clone());
                }
                cursor.next_token();
            }
        }
        if !cur_mod.is_empty() {
            let span = index.span(start_byte, end_byte, source);
            imports.push(ImportDecl {
                raw_specifier: normalize_signature(span.slice_safe(source)),
                module_path: cur_mod,
                items: Vec::new(),
                namespace_alias: alias,
                is_wildcard: false,
                is_relative: false,
                relative_up: 0,
                span,
            });
        }
        return;
    }

    let mut relative_up = 0usize;
    let mut mod_path = Vec::new();
    while let Some(tok) = cursor.peek() {
        if tok.is_ident("import") || tok.kind == TokenKind::Newline {
            break;
        }
        match tok.kind {
            TokenKind::Dot if mod_path.is_empty() => relative_up += 1,
            TokenKind::Ellipsis if mod_path.is_empty() => relative_up += 3,
            TokenKind::Ident => mod_path.push(tok.text.clone()),
            _ => {}
        }
        end_byte = tok.end_byte;
        cursor.next_token();
    }
    let _ = cursor.eat_ident("import");
    let mut items = Vec::new();
    let mut is_wildcard = false;
    let mut in_parens = false;
    while let Some(tok) = cursor.peek() {
        if tok.kind == TokenKind::Newline && !in_parens {
            break;
        }
        end_byte = tok.end_byte;
        match tok.kind {
            TokenKind::LParen => {
                in_parens = true;
                cursor.next_token();
            }
            TokenKind::RParen => {
                cursor.next_token();
                break;
            }
            TokenKind::Star => {
                is_wildcard = true;
                cursor.next_token();
            }
            TokenKind::Ident => {
                let orig = tok.clone();
                cursor.next_token();
                let local_alias = cursor
                    .eat_ident("as")
                    .and_then(|_| cursor.eat_kind(TokenKind::Ident))
                    .inspect(|a| end_byte = a.end_byte)
                    .map(|a| a.text.clone());
                references.push(
                    SymbolRef::new(file_path, orig.text.clone(), RefKind::Import, orig.span(index, source), None)
                        .with_qualifier((!mod_path.is_empty()).then(|| mod_path.join("."))),
                );
                items.push(ImportItem { original_name: orig.text, local_alias });
            }
            _ => {
                cursor.next_token();
            }
        }
    }
    let span = index.span(start_byte, end_byte, source);
    imports.push(ImportDecl {
        raw_specifier: normalize_signature(span.slice_safe(source)),
        module_path: mod_path,
        items,
        namespace_alias: None,
        is_wildcard,
        is_relative: relative_up > 0,
        relative_up,
        span,
    });
}

fn parse_py_params(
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
        if tok.kind == TokenKind::Newline {
            continue;
        }
        match tok.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                depth += 1;
                chunk.push(tok.clone());
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth -= 1;
                if depth == 0 {
                    if let Some(p) = build_py_param(&chunk, index, source, file_path, references) {
                        params.push(p);
                    }
                    break;
                }
                chunk.push(tok.clone());
            }
            TokenKind::Comma if depth == 1 => {
                if let Some(p) = build_py_param(&chunk, index, source, file_path, references) {
                    params.push(p);
                }
                chunk.clear();
            }
            _ => chunk.push(tok.clone()),
        }
    }
    params
}

fn build_py_param(
    chunk: &[LexToken],
    index: &LineIndex,
    source: &str,
    file_path: &str,
    references: &mut Vec<SymbolRef>,
) -> Option<ParamSpec> {
    let first_ident_pos = chunk.iter().position(|t| t.kind == TokenKind::Ident)?;
    let is_variadic = chunk[..first_ident_pos].iter().any(|t| t.kind == TokenKind::Star);
    let name = chunk[first_ident_pos].text.clone();
    let eq_pos = chunk.iter().position(|t| t.kind == TokenKind::Assign);
    let colon_pos = chunk.iter().position(|t| t.kind == TokenKind::Colon);

    let type_annotation = colon_pos.and_then(|cp| {
        let slice = &chunk[cp + 1..eq_pos.unwrap_or(chunk.len())];
        for t in slice {
            if t.kind == TokenKind::Ident && !is_py_ignorable(&t.text) {
                references.push(SymbolRef::new(file_path, t.text.clone(), RefKind::TypeRef, t.span(index, source), None));
            }
        }
        slice.first().zip(slice.last()).map(|(f, l)| {
            normalize_signature(index.span(f.start_byte, l.end_byte, source).slice_safe(source))
        })
    });
    let default_value = eq_pos.and_then(|ep| {
        let slice = &chunk[ep + 1..];
        slice.first().zip(slice.last()).map(|(f, l)| {
            normalize_signature(index.span(f.start_byte, l.end_byte, source).slice_safe(source))
        })
    });
    Some(ParamSpec { name, type_annotation, default_value, is_variadic })
}

fn extract_py_docstring(raw_lit: &str) -> Option<String> {
    let mut s = raw_lit;
    while s.chars().next().is_some_and(|c| matches!(c, 'r' | 'R' | 'u' | 'U' | 'f' | 'F' | 'b' | 'B')) {
        s = &s[1..];
    }
    let body = s
        .strip_prefix("\"\"\"")
        .and_then(|x| x.strip_suffix("\"\"\""))
        .or_else(|| s.strip_prefix("'''").and_then(|x| x.strip_suffix("'''")))
        .unwrap_or_else(|| s.trim_matches(['"', '\'']));
    let summary: Vec<&str> = body.lines().map(str::trim).filter(|l| !l.is_empty()).take(2).collect();
    (!summary.is_empty()).then(|| summary.join(" "))
}

fn py_qualify(scopes: &[PyScope], name: &str) -> String {
    scopes.last().map_or_else(|| name.to_string(), |s| format!("{}.{name}", s.qname))
}

fn py_visibility(name: &str) -> Visibility {
    if name.starts_with("__") && name.ends_with("__") || !name.starts_with('_') {
        Visibility::Public
    } else {
        Visibility::Private
    }
}

fn is_py_ignorable(ident: &str) -> bool {
    PY_IGNORABLE.contains(&ident)
}
