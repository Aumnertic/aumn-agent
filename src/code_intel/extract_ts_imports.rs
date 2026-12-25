use crate::code_intel::lexer::{LexToken, TokenCursor, TokenKind, normalize_signature};
use crate::code_intel::types::{
    ImportDecl, ImportItem, LineIndex, ParamSpec, RefKind, SymbolId, SymbolRef, TextSpan,
};

pub(crate) const TS_IGNORABLE: &[&str] = &[
    "abstract", "as", "async", "await", "break", "case", "catch", "class", "const", "continue",
    "debugger", "declare", "default", "delete", "do", "else", "enum", "export", "extends", "false",
    "finally", "for", "from", "function", "get", "if", "implements", "import", "in", "instanceof",
    "interface", "keyof", "let", "module", "namespace", "new", "null", "of", "override", "private",
    "protected", "public", "readonly", "return", "satisfies", "set", "static", "super", "switch",
    "this", "throw", "true", "try", "type", "typeof", "undefined", "var", "void", "while", "yield",
    "any", "bigint", "boolean", "never", "number", "object", "string", "symbol", "unknown",
    "Array", "Promise", "Record", "Partial", "Required", "Readonly", "Map", "Set",
];

pub(crate) fn is_ts_ignorable(ident: &str) -> bool {
    TS_IGNORABLE.contains(&ident)
}

pub(crate) fn parse_es_import(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    imports: &mut Vec<ImportDecl>,
    references: &mut Vec<SymbolRef>,
) {
    let Some(imp_tok) = cursor.eat_ident("import") else {
        return;
    };
    let start_byte = imp_tok.start_byte;
    let _ = cursor.eat_ident("type");

    if let Some(lit) = cursor.eat_kind(TokenKind::StringLit) {
        let end_b = cursor
            .eat_kind(TokenKind::Semicolon)
            .map_or(lit.end_byte, |s| s.end_byte);
        imports.push(build_js_import_decl(
            lit.text.trim_matches(['"', '\'', '`']),
            Vec::new(),
            None,
            false,
            index.span(start_byte, end_b, source),
        ));
        return;
    }

    let mut items = Vec::new();
    let mut namespace_alias = None;
    let mut is_wildcard = false;

    while let Some(tok) = cursor.peek() {
        if tok.is_ident("from") || tok.kind == TokenKind::Semicolon {
            break;
        }
        if tok.kind == TokenKind::Star {
            is_wildcard = true;
            cursor.next_token();
            let _ = cursor.eat_ident("as");
            namespace_alias = cursor.eat_kind(TokenKind::Ident).map(|ns| ns.text.clone());
        } else if tok.kind == TokenKind::LBrace {
            cursor.next_token();
            while let Some(it) = cursor.peek() {
                if it.kind == TokenKind::RBrace {
                    cursor.next_token();
                    break;
                }
                if it.is_ident("type") && cursor.peek_n(1).is_some_and(|n| n.kind == TokenKind::Ident)
                {
                    cursor.next_token();
                    continue;
                }
                if it.kind == TokenKind::Ident {
                    let orig = it.clone();
                    cursor.next_token();
                    let alias = cursor
                        .eat_ident("as")
                        .and_then(|_| cursor.eat_kind(TokenKind::Ident))
                        .map(|a| a.text.clone());
                    references.push(SymbolRef::new(
                        file_path,
                        orig.text.clone(),
                        RefKind::Import,
                        orig.span(index, source),
                        None,
                    ));
                    items.push(ImportItem {
                        original_name: orig.text,
                        local_alias: alias,
                    });
                    continue;
                }
                cursor.next_token();
            }
        } else if tok.kind == TokenKind::Ident {
            let def_tok = tok.clone();
            cursor.next_token();
            references.push(SymbolRef::new(
                file_path,
                def_tok.text.clone(),
                RefKind::Import,
                def_tok.span(index, source),
                None,
            ));
            items.push(ImportItem {
                original_name: "default".to_string(),
                local_alias: Some(def_tok.text),
            });
            let _ = cursor.eat_kind(TokenKind::Comma);
        } else {
            cursor.next_token();
        }
    }

    let _ = cursor.eat_ident("from");
    if let Some(spec) = cursor.eat_kind(TokenKind::StringLit) {
        let end_b = cursor
            .eat_kind(TokenKind::Semicolon)
            .map_or(spec.end_byte, |s| s.end_byte);
        imports.push(build_js_import_decl(
            spec.text.trim_matches(['"', '\'', '`']),
            items,
            namespace_alias,
            is_wildcard,
            index.span(start_byte, end_b, source),
        ));
    }
}

pub(crate) fn parse_es_reexport(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    start_byte: usize,
    imports: &mut Vec<ImportDecl>,
) {
    let mut items = Vec::new();
    let is_wildcard = cursor.eat_kind(TokenKind::Star).is_some();
    if !is_wildcard && cursor.eat_kind(TokenKind::LBrace).is_some() {
        while let Some(it) = cursor.peek() {
            if it.kind == TokenKind::RBrace {
                cursor.next_token();
                break;
            }
            if it.kind == TokenKind::Ident {
                let orig = it.text.clone();
                cursor.next_token();
                let alias = cursor
                    .eat_ident("as")
                    .and_then(|_| cursor.eat_kind(TokenKind::Ident))
                    .map(|a| a.text.clone());
                items.push(ImportItem {
                    original_name: orig,
                    local_alias: alias,
                });
                continue;
            }
            cursor.next_token();
        }
    }
    if cursor.eat_ident("from").is_some()
        && let Some(spec) = cursor.eat_kind(TokenKind::StringLit)
    {
        let end_b = cursor
            .eat_kind(TokenKind::Semicolon)
            .map_or(spec.end_byte, |s| s.end_byte);
        imports.push(build_js_import_decl(
            spec.text.trim_matches(['"', '\'', '`']),
            items,
            None,
            is_wildcard,
            index.span(start_byte, end_b, source),
        ));
    }
}

pub(crate) fn build_js_import_decl(
    raw_mod: &str,
    items: Vec<ImportItem>,
    namespace_alias: Option<String>,
    is_wildcard: bool,
    span: TextSpan,
) -> ImportDecl {
    let is_relative = raw_mod.starts_with("./") || raw_mod.starts_with("../") || raw_mod == ".";
    let mut relative_up = 0usize;
    let mut module_path = Vec::new();
    for seg in raw_mod.split('/') {
        match seg {
            "" | "." => {}
            ".." => relative_up += 1,
            other => module_path.push(other.to_string()),
        }
    }
    ImportDecl {
        raw_specifier: raw_mod.to_string(),
        module_path,
        items,
        namespace_alias,
        is_wildcard,
        is_relative,
        relative_up,
        span,
    }
}

pub(crate) fn parse_ts_params(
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
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                depth += 1;
                chunk.push(tok.clone());
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth -= 1;
                if depth == 0 {
                    if let Some(p) = build_ts_param(&chunk, index, source, file_path, references) {
                        params.push(p);
                    }
                    break;
                }
                chunk.push(tok.clone());
            }
            TokenKind::Comma if depth == 1 => {
                if let Some(p) = build_ts_param(&chunk, index, source, file_path, references) {
                    params.push(p);
                }
                chunk.clear();
            }
            _ => chunk.push(tok.clone()),
        }
    }
    params
}

fn build_ts_param(
    chunk: &[LexToken],
    index: &LineIndex,
    source: &str,
    file_path: &str,
    references: &mut Vec<SymbolRef>,
) -> Option<ParamSpec> {
    if chunk.is_empty() {
        return None;
    }
    let is_variadic = chunk.first().is_some_and(|t| t.kind == TokenKind::Ellipsis);
    let colon_pos = chunk.iter().position(|t| t.kind == TokenKind::Colon);
    let eq_pos = chunk.iter().position(|t| t.kind == TokenKind::Assign);
    let head_end = colon_pos.or(eq_pos).unwrap_or(chunk.len());
    let name = chunk[..head_end]
        .iter()
        .rev()
        .find(|t| t.kind == TokenKind::Ident && !is_ts_ignorable(&t.text))
        .map_or_else(|| "{...}".to_string(), |t| t.text.clone());

    let type_annotation = colon_pos.and_then(|cp| {
        let slice = &chunk[cp + 1..eq_pos.unwrap_or(chunk.len())];
        for t in slice {
            if t.kind == TokenKind::Ident && !is_ts_ignorable(&t.text) {
                references.push(SymbolRef::new(
                    file_path,
                    t.text.clone(),
                    RefKind::TypeRef,
                    t.span(index, source),
                    None,
                ));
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
    Some(ParamSpec {
        name,
        type_annotation,
        default_value,
        is_variadic,
    })
}

pub(crate) fn detect_arrow_fn(cursor: &TokenCursor<'_>) -> bool {
    let mut offset = usize::from(cursor.peek_n(0).is_some_and(|t| t.is_ident("async")));
    if cursor.peek_n(offset).is_some_and(|t| t.kind == TokenKind::LAngle) {
        let mut d = 1usize;
        offset += 1;
        while let Some(t) = cursor.peek_n(offset) {
            offset += 1;
            match t.kind {
                TokenKind::LAngle => d += 1,
                TokenKind::RAngle => {
                    d -= 1;
                    if d == 0 {
                        break;
                    }
                }
                TokenKind::Semicolon | TokenKind::LBrace => return false,
                _ => {}
            }
        }
    }
    if cursor.peek_n(offset).is_some_and(|t| t.kind == TokenKind::LParen) {
        let mut d = 1usize;
        offset += 1;
        while let Some(t) = cursor.peek_n(offset) {
            offset += 1;
            if t.kind == TokenKind::LParen {
                d += 1;
            } else if t.kind == TokenKind::RParen {
                d -= 1;
                if d == 0 {
                    break;
                }
            }
        }
        while let Some(t) = cursor.peek_n(offset) {
            if t.kind == TokenKind::FatArrow {
                return true;
            }
            if matches!(t.kind, TokenKind::Semicolon | TokenKind::LBrace | TokenKind::Assign) {
                return false;
            }
            offset += 1;
        }
    } else if cursor.peek_n(offset).is_some_and(|t| t.kind == TokenKind::Ident)
        && cursor
            .peek_n(offset + 1)
            .is_some_and(|t| t.kind == TokenKind::FatArrow)
    {
        return true;
    }
    false
}

pub(crate) fn scan_ts_block_refs(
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
    let mut prev_kind = None;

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
            TokenKind::Ident if !is_ts_ignorable(&tok.text) => {
                let is_call = cursor.peek().is_some_and(|n| n.kind == TokenKind::LParen);
                let is_jsx = prev_kind == Some(TokenKind::LAngle)
                    && tok.text.chars().next().is_some_and(|c| c.is_ascii_uppercase());
                if is_call || is_jsx {
                    references.push(SymbolRef::new(
                        file_path,
                        tok.text.clone(),
                        RefKind::Call,
                        tok.span(index, source),
                        enclosing,
                    ));
                }
            }
            _ => {}
        }
        prev_kind = Some(tok.kind);
    }
    Some(end_byte)
}

pub(crate) fn scan_ts_expr_refs(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    enclosing: Option<SymbolId>,
    references: &mut Vec<SymbolRef>,
) -> Option<usize> {
    let mut depth = 0usize;
    let mut end_byte = 0usize;
    while let Some(tok) = cursor.peek() {
        if tok.kind == TokenKind::Semicolon && depth == 0 {
            let b = tok.end_byte;
            cursor.next_token();
            return Some(b);
        }
        if tok.kind == TokenKind::LBrace && depth == 0 {
            return scan_ts_block_refs(cursor, index, source, file_path, enclosing, references);
        }
        end_byte = tok.end_byte;
        match tok.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => depth += 1,
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                if depth == 0 {
                    break;
                }
                depth -= 1;
            }
            TokenKind::Ident
                if !is_ts_ignorable(&tok.text)
                    && cursor.peek_n(1).is_some_and(|n| n.kind == TokenKind::LParen) =>
            {
                references.push(SymbolRef::new(
                    file_path,
                    tok.text.clone(),
                    RefKind::Call,
                    tok.span(index, source),
                    enclosing,
                ));
            }
            _ => {}
        }
        cursor.next_token();
    }
    Some(end_byte)
}
