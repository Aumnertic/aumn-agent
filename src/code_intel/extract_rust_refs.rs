use crate::code_intel::lexer::{
    LexToken, TokenCursor, TokenKind, clean_doc_summary, normalize_signature,
};
use crate::code_intel::types::{
    ImportDecl, ImportItem, LineIndex, ParamSpec, RefKind, SymbolDef, SymbolId, SymbolKind,
    SymbolRef, Visibility,
};

pub(crate) const RUST_IGNORABLE: &[&str] = &[
    "as", "async", "await", "break", "const", "continue", "crate", "dyn", "else", "enum",
    "extern", "false", "fn", "for", "if", "impl", "in", "let", "loop", "match", "mod", "move",
    "mut", "pub", "ref", "return", "self", "Self", "static", "struct", "super", "trait", "true",
    "type", "unsafe", "use", "where", "while", "gen", "bool", "char", "f32", "f64", "i8", "i16",
    "i32", "i64", "i128", "isize", "str", "u8", "u16", "u32", "u64", "u128", "usize",
];

pub(crate) fn is_rust_ignorable(ident: &str) -> bool {
    RUST_IGNORABLE.contains(&ident)
}

pub(crate) fn parse_rust_visibility(cursor: &mut TokenCursor<'_>) -> Option<Visibility> {
    cursor.eat_ident("pub")?;
    if cursor.eat_kind(TokenKind::LParen).is_some() {
        let vis = if cursor.eat_ident("crate").is_some() {
            Visibility::Crate
        } else if cursor.eat_ident("super").is_some() || cursor.eat_ident("in").is_some() {
            Visibility::Protected
        } else {
            Visibility::Private
        };
        while cursor.next_token().is_some_and(|t| t.kind != TokenKind::RParen) {}
        Some(vis)
    } else {
        Some(Visibility::Public)
    }
}

pub(crate) fn parse_rust_use_stmt(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    start_byte: usize,
    imports: &mut Vec<ImportDecl>,
    references: &mut Vec<SymbolRef>,
) {
    let mut tree_tokens = Vec::new();
    let mut end_byte = start_byte;
    while let Some(tok) = cursor.next_token() {
        end_byte = tok.end_byte;
        if tok.kind == TokenKind::Semicolon {
            break;
        }
        tree_tokens.push(tok.clone());
    }
    let span = index.span(start_byte, end_byte, source);
    let raw_specifier = normalize_signature(span.slice_safe(source));
    let mut expanded = Vec::new();
    expand_use_tree(&tree_tokens, &[], &mut expanded);

    for (path, item_opt, is_wildcard) in expanded {
        let is_relative = path
            .first()
            .is_some_and(|s| matches!(s.as_str(), "crate" | "self" | "super"));
        let relative_up = path.iter().take_while(|s| s.as_str() == "super").count();
        let mut items = Vec::new();
        if let Some(item) = item_opt {
            references.push(
                SymbolRef::new(file_path, item.original_name.clone(), RefKind::Import, span, None)
                    .with_qualifier((!path.is_empty()).then(|| path.join("::"))),
            );
            items.push(item);
        }
        imports.push(ImportDecl {
            raw_specifier: raw_specifier.clone(),
            module_path: path,
            items,
            namespace_alias: None,
            is_wildcard,
            is_relative,
            relative_up,
            span,
        });
    }
}

fn expand_use_tree(
    tokens: &[LexToken],
    prefix: &[String],
    out: &mut Vec<(Vec<String>, Option<ImportItem>, bool)>,
) {
    let mut cur_path = prefix.to_vec();
    let mut i = usize::from(tokens.first().is_some_and(|t| t.kind == TokenKind::DoubleColon));
    while i < tokens.len() {
        let tok = &tokens[i];
        match tok.kind {
            TokenKind::Ident => {
                if tokens.get(i + 1).is_some_and(|n| n.is_ident("as"))
                    && let Some(alias_tok) = tokens.get(i + 2)
                {
                    out.push((
                        cur_path,
                        Some(ImportItem {
                            original_name: tok.text.clone(),
                            local_alias: Some(alias_tok.text.clone()),
                        }),
                        false,
                    ));
                    return;
                }
                cur_path.push(tok.text.clone());
                i += 1;
            }
            TokenKind::DoubleColon => i += 1,
            TokenKind::Star => {
                out.push((cur_path, None, true));
                return;
            }
            TokenKind::LBrace => {
                let mut depth = 1usize;
                let mut group_start = i + 1;
                for j in (i + 1)..tokens.len() {
                    match tokens[j].kind {
                        TokenKind::LBrace => depth += 1,
                        TokenKind::RBrace => {
                            depth -= 1;
                            if depth == 0 {
                                if group_start < j {
                                    expand_use_tree(&tokens[group_start..j], &cur_path, out);
                                }
                                break;
                            }
                        }
                        TokenKind::Comma if depth == 1 => {
                            if group_start < j {
                                expand_use_tree(&tokens[group_start..j], &cur_path, out);
                            }
                            group_start = j + 1;
                        }
                        _ => {}
                    }
                }
                return;
            }
            _ => i += 1,
        }
    }
    if let Some(last) = cur_path.pop() {
        let orig = if last == "self" {
            let Some(m) = cur_path.last().cloned() else {
                return;
            };
            m
        } else {
            last
        };
        out.push((
            cur_path,
            Some(ImportItem {
                original_name: orig,
                local_alias: None,
            }),
            false,
        ));
    }
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn parse_adt_body(
    cursor: &mut TokenCursor<'_>,
    adt_kind: SymbolKind,
    parent_id: SymbolId,
    parent_qname: &str,
    file_path: &str,
    index: &LineIndex,
    source: &str,
    full_end: &mut usize,
    references: &mut Vec<SymbolRef>,
) -> Vec<SymbolDef> {
    let mut members = Vec::new();
    if cursor.eat_kind(TokenKind::LBrace).is_none() {
        return members;
    }
    let mut docs = Vec::new();
    while let Some(tok) = cursor.peek() {
        if tok.kind == TokenKind::RBrace {
            *full_end = tok.end_byte;
            cursor.next_token();
            break;
        }
        if tok.kind == TokenKind::DocComment {
            docs.push(tok.text.clone());
            cursor.next_token();
            continue;
        }
        if tok.kind == TokenKind::Hash {
            cursor.next_token();
            let _ = cursor.skip_balanced(TokenKind::LBracket, TokenKind::RBracket);
            continue;
        }
        let m_start = tok.start_byte;
        let vis = parse_rust_visibility(cursor).unwrap_or(if adt_kind == SymbolKind::Enum {
            Visibility::Public
        } else {
            Visibility::Private
        });
        let Some(name_tok) = cursor.eat_kind(TokenKind::Ident) else {
            cursor.next_token();
            docs.clear();
            continue;
        };
        let member_kind = if adt_kind == SymbolKind::Enum {
            SymbolKind::EnumVariant
        } else {
            SymbolKind::Field
        };
        let m_name = name_tok.text.clone();
        let sel_span = name_tok.span(index, source);
        let mut m_end = sel_span.end_byte;
        while let Some(t) = cursor.peek() {
            if matches!(t.kind, TokenKind::Comma | TokenKind::RBrace) {
                break;
            }
            if t.kind == TokenKind::LBrace {
                if let Some(c) = cursor.skip_balanced(TokenKind::LBrace, TokenKind::RBrace) {
                    m_end = c.end_byte;
                }
            } else if t.kind == TokenKind::LParen {
                if let Some(c) = cursor.skip_balanced(TokenKind::LParen, TokenKind::RParen) {
                    m_end = c.end_byte;
                }
            } else {
                if t.kind == TokenKind::Ident && !is_rust_ignorable(&t.text) {
                    references.push(SymbolRef::new(
                        file_path,
                        t.text.clone(),
                        RefKind::TypeRef,
                        t.span(index, source),
                        Some(parent_id),
                    ));
                }
                m_end = t.end_byte;
                cursor.next_token();
            }
        }
        let _ = cursor.eat_kind(TokenKind::Comma);
        let span = index.span(m_start, m_end, source);
        let qname = format!("{parent_qname}::{m_name}");
        members.push(
            SymbolDef::new(
                file_path,
                m_name,
                qname,
                member_kind,
                vis,
                span,
                sel_span,
                normalize_signature(span.slice_safe(source)),
            )
            .with_doc(clean_doc_summary(&docs))
            .with_parent(Some(parent_id)),
        );
        docs.clear();
    }
    members
}

pub(crate) fn parse_rust_params(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    references: &mut Vec<SymbolRef>,
) -> Vec<ParamSpec> {
    let mut params = Vec::new();
    if cursor.eat_kind(TokenKind::LParen).is_none() {
        return params;
    }
    let mut depth = 1usize;
    let mut chunk: Vec<LexToken> = Vec::new();
    while let Some(tok) = cursor.next_token() {
        match tok.kind {
            TokenKind::LParen | TokenKind::LBracket | TokenKind::LBrace => {
                depth += 1;
                chunk.push(tok.clone());
            }
            TokenKind::RParen | TokenKind::RBracket | TokenKind::RBrace => {
                depth -= 1;
                if depth == 0 {
                    if !chunk.is_empty() {
                        params.push(build_rust_param(&chunk, index, source, file_path, references));
                    }
                    break;
                }
                chunk.push(tok.clone());
            }
            TokenKind::Comma if depth == 1 => {
                if !chunk.is_empty() {
                    params.push(build_rust_param(&chunk, index, source, file_path, references));
                    chunk.clear();
                }
            }
            _ => chunk.push(tok.clone()),
        }
    }
    params
}

fn build_rust_param(
    chunk: &[LexToken],
    index: &LineIndex,
    source: &str,
    file_path: &str,
    references: &mut Vec<SymbolRef>,
) -> ParamSpec {
    if let Some(colon_idx) = chunk.iter().position(|t| t.kind == TokenKind::Colon) {
        let name = chunk[..colon_idx]
            .iter()
            .rev()
            .find(|t| t.kind == TokenKind::Ident && !matches!(t.text.as_str(), "mut" | "ref"))
            .map_or_else(|| "_".to_string(), |t| t.text.clone());
        let type_part = &chunk[colon_idx + 1..];
        for t in type_part {
            if t.kind == TokenKind::Ident && !is_rust_ignorable(&t.text) {
                references.push(SymbolRef::new(
                    file_path,
                    t.text.clone(),
                    RefKind::TypeRef,
                    t.span(index, source),
                    None,
                ));
            }
        }
        let type_annotation = type_part.first().zip(type_part.last()).map(|(f, l)| {
            normalize_signature(index.span(f.start_byte, l.end_byte, source).slice_safe(source))
        });
        ParamSpec {
            name,
            type_annotation,
            default_value: None,
            is_variadic: false,
        }
    } else {
        let raw = chunk.first().zip(chunk.last()).map_or_else(
            || "self".to_string(),
            |(f, l)| {
                normalize_signature(index.span(f.start_byte, l.end_byte, source).slice_safe(source))
            },
        );
        ParamSpec {
            name: raw,
            type_annotation: None,
            default_value: None,
            is_variadic: false,
        }
    }
}

pub(crate) fn scan_rust_body_refs(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    enclosing: Option<SymbolId>,
    references: &mut Vec<SymbolRef>,
) -> Option<usize> {
    cursor.eat_kind(TokenKind::LBrace)?;
    let mut depth = 1usize;
    let mut prev_ident: Option<String> = None;
    let mut prev_sep: Option<TokenKind> = None;
    let mut end_byte = 0usize;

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
            TokenKind::Ident => {
                if !is_rust_ignorable(&tok.text) {
                    let next_k = cursor.peek().map(|n| n.kind);
                    let qual = matches!(prev_sep, Some(TokenKind::DoubleColon | TokenKind::Dot))
                        .then(|| prev_ident.clone())
                        .flatten();
                    if next_k == Some(TokenKind::Bang) {
                        references.push(
                            SymbolRef::new(
                                file_path,
                                tok.text.clone(),
                                RefKind::MacroInvoke,
                                tok.span(index, source),
                                enclosing,
                            )
                            .with_qualifier(qual),
                        );
                    } else if next_k == Some(TokenKind::LParen) {
                        references.push(
                            SymbolRef::new(
                                file_path,
                                tok.text.clone(),
                                RefKind::Call,
                                tok.span(index, source),
                                enclosing,
                            )
                            .with_qualifier(qual),
                        );
                    } else if tok.text.chars().next().is_some_and(|c| c.is_ascii_uppercase())
                        && matches!(next_k, Some(TokenKind::LBrace | TokenKind::DoubleColon))
                    {
                        references.push(SymbolRef::new(
                            file_path,
                            tok.text.clone(),
                            RefKind::TypeRef,
                            tok.span(index, source),
                            enclosing,
                        ));
                    } else if prev_sep == Some(TokenKind::Dot) {
                        references.push(
                            SymbolRef::new(
                                file_path,
                                tok.text.clone(),
                                RefKind::FieldAccess,
                                tok.span(index, source),
                                enclosing,
                            )
                            .with_qualifier(prev_ident.clone()),
                        );
                    }
                }
                prev_ident = Some(tok.text.clone());
                prev_sep = None;
                continue;
            }
            TokenKind::Dot | TokenKind::DoubleColon => {
                prev_sep = Some(tok.kind);
                continue;
            }
            _ => {}
        }
        prev_ident = None;
        prev_sep = None;
    }
    Some(end_byte)
}
