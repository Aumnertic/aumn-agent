use std::collections::HashSet;

use crate::code_intel::lexer::{SourceScanner, TokenCursor, TokenKind, normalize_signature};
use crate::code_intel::types::{
    FileOutline, Language, LineIndex, RefKind, SymbolDef, SymbolId, SymbolKind, SymbolRef,
    TextSpan, Visibility,
};

const SQL_CONSTRAINT_HEADS: &[&str] = &[
    "CONSTRAINT",
    "PRIMARY",
    "FOREIGN",
    "UNIQUE",
    "CHECK",
    "INDEX",
    "KEY",
    "EXCLUDE",
    "PERIOD",
];

const SQL_STOP_WORDS: &[&str] = &[
    "SELECT", "WHERE", "GROUP", "ORDER", "HAVING", "LIMIT", "OFFSET", "UNION", "INTERSECT",
    "EXCEPT", "VALUES", "SET", "ON", "USING", "AS", "LEFT", "RIGHT", "INNER", "OUTER", "CROSS",
    "FULL", "NATURAL", "JOIN", "LATERAL",
];

pub fn extract_sql_outline(file_path: &str, source: &str) -> FileOutline {
    let index = LineIndex::new(source);
    let tokens = SourceScanner::tokenize_all(source, Language::Sql);
    let mut cursor = TokenCursor::new(&tokens, true);

    let mut definitions: Vec<SymbolDef> = Vec::new();
    let mut references: Vec<SymbolRef> = Vec::new();
    let mut active_ctes: HashSet<String> = HashSet::new();

    while let Some(tok) = cursor.peek() {
        if tok.kind == TokenKind::Semicolon {
            active_ctes.clear();
            cursor.next_token();
            continue;
        }

        if tok.is_ident_ci("WITH") {
            cursor.next_token();
            let _ = cursor.eat_ident_ci("RECURSIVE");
            parse_sql_cte_headers(&mut cursor, &index, source, file_path, &mut active_ctes, &mut references);
            continue;
        }

        if tok.is_ident_ci("CREATE") {
            let stmt_start = tok.start_byte;
            cursor.next_token();
            if cursor.eat_ident_ci("OR").is_some() {
                let _ = cursor.eat_ident_ci("REPLACE");
            }
            while let Some(mod_tok) = cursor.peek() {
                if mod_tok.is_ident_ci("TEMP")
                    || mod_tok.is_ident_ci("TEMPORARY")
                    || mod_tok.is_ident_ci("MATERIALIZED")
                    || mod_tok.is_ident_ci("UNIQUE")
                    || mod_tok.is_ident_ci("CONCURRENTLY")
                    || mod_tok.is_ident_ci("UNLOGGED")
                {
                    cursor.next_token();
                } else {
                    break;
                }
            }

            let Some(obj_kw) = cursor.peek().cloned() else {
                break;
            };

            if obj_kw.is_ident_ci("TABLE") {
                cursor.next_token();
                skip_if_not_exists(&mut cursor);
                if let Some((raw_name, qname, sel_span)) = parse_sql_qualified_name(&mut cursor, &index, source) {
                    let tbl_id = SymbolId::derive(file_path, &qname, SymbolKind::Table, sel_span.start.line);
                    let mut end_b = sel_span.end_byte;
                    let mut columns = Vec::new();
                    if cursor.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
                        columns = parse_sql_table_columns(
                            &mut cursor,
                            tbl_id,
                            &qname,
                            file_path,
                            &index,
                            source,
                            &mut end_b,
                            &mut references,
                        );
                    }
                    end_b = consume_until_semicolon_with_refs(
                        &mut cursor,
                        &index,
                        source,
                        file_path,
                        Some(tbl_id),
                        &active_ctes,
                        &mut references,
                    )
                    .max(end_b);

                    definitions.push(SymbolDef::new(
                        file_path,
                        raw_name,
                        qname.clone(),
                        SymbolKind::Table,
                        Visibility::Public,
                        index.span(stmt_start, end_b, source),
                        sel_span,
                        format!("CREATE TABLE {qname}"),
                    ));
                    definitions.extend(columns);
                    active_ctes.clear();
                    continue;
                }
            } else if obj_kw.is_ident_ci("VIEW") {
                cursor.next_token();
                skip_if_not_exists(&mut cursor);
                if let Some((raw_name, qname, sel_span)) = parse_sql_qualified_name(&mut cursor, &index, source) {
                    let view_id = SymbolId::derive(file_path, &qname, SymbolKind::View, sel_span.start.line);
                    let end_b = consume_until_semicolon_with_refs(
                        &mut cursor,
                        &index,
                        source,
                        file_path,
                        Some(view_id),
                        &active_ctes,
                        &mut references,
                    )
                    .max(sel_span.end_byte);
                    definitions.push(SymbolDef::new(
                        file_path,
                        raw_name,
                        qname.clone(),
                        SymbolKind::View,
                        Visibility::Public,
                        index.span(stmt_start, end_b, source),
                        sel_span,
                        format!("CREATE VIEW {qname}"),
                    ));
                    active_ctes.clear();
                    continue;
                }
            } else if obj_kw.is_ident_ci("INDEX") {
                cursor.next_token();
                let _ = cursor.eat_ident_ci("CONCURRENTLY");
                skip_if_not_exists(&mut cursor);
                if let Some((raw_name, qname, sel_span)) = parse_sql_qualified_name(&mut cursor, &index, source) {
                    let idx_id = SymbolId::derive(file_path, &qname, SymbolKind::Index, sel_span.start.line);
                    let mut sig_target = String::new();
                    if cursor.eat_ident_ci("ON").is_some() {
                        let _ = cursor.eat_ident_ci("ONLY");
                        if let Some((t_name, t_qname, t_span)) =
                            parse_sql_qualified_name(&mut cursor, &index, source)
                        {
                            sig_target = format!(" ON {t_qname}");
                            references.push(SymbolRef::new(
                                file_path,
                                t_name,
                                RefKind::TableRef,
                                t_span,
                                Some(idx_id),
                            ));
                        }
                    }
                    let end_b = consume_until_semicolon_with_refs(
                        &mut cursor,
                        &index,
                        source,
                        file_path,
                        Some(idx_id),
                        &active_ctes,
                        &mut references,
                    )
                    .max(sel_span.end_byte);
                    definitions.push(SymbolDef::new(
                        file_path,
                        raw_name,
                        qname.clone(),
                        SymbolKind::Index,
                        Visibility::Public,
                        index.span(stmt_start, end_b, source),
                        sel_span,
                        format!("CREATE INDEX {qname}{sig_target}"),
                    ));
                    active_ctes.clear();
                    continue;
                }
            } else if obj_kw.is_ident_ci("FUNCTION") || obj_kw.is_ident_ci("PROCEDURE") {
                let label = obj_kw.text.to_ascii_uppercase();
                cursor.next_token();
                if let Some((raw_name, qname, sel_span)) = parse_sql_qualified_name(&mut cursor, &index, source) {
                    let mut sig_end = sel_span.end_byte;
                    if cursor.peek().is_some_and(|t| t.kind == TokenKind::LParen)
                        && let Some(c) = cursor.skip_balanced(TokenKind::LParen, TokenKind::RParen)
                    {
                        sig_end = c.end_byte;
                    }
                    let fn_id = SymbolId::derive(file_path, &qname, SymbolKind::Function, sel_span.start.line);
                    let end_b = consume_until_semicolon_with_refs(
                        &mut cursor,
                        &index,
                        source,
                        file_path,
                        Some(fn_id),
                        &active_ctes,
                        &mut references,
                    )
                    .max(sig_end);
                    let sig = normalize_signature(
                        index.span(stmt_start, sig_end, source).slice_safe(source),
                    );
                    definitions.push(SymbolDef::new(
                        file_path,
                        raw_name,
                        qname,
                        SymbolKind::Function,
                        Visibility::Public,
                        index.span(stmt_start, end_b, source),
                        sel_span,
                        if sig.is_empty() { label } else { sig },
                    ));
                    active_ctes.clear();
                    continue;
                }
            } else if obj_kw.is_ident_ci("TRIGGER") {
                cursor.next_token();
                if let Some((raw_name, qname, sel_span)) = parse_sql_qualified_name(&mut cursor, &index, source) {
                    let trg_id = SymbolId::derive(file_path, &qname, SymbolKind::Trigger, sel_span.start.line);
                    let end_b = consume_until_semicolon_with_refs(
                        &mut cursor,
                        &index,
                        source,
                        file_path,
                        Some(trg_id),
                        &active_ctes,
                        &mut references,
                    )
                    .max(sel_span.end_byte);
                    definitions.push(SymbolDef::new(
                        file_path,
                        raw_name,
                        qname.clone(),
                        SymbolKind::Trigger,
                        Visibility::Public,
                        index.span(stmt_start, end_b, source),
                        sel_span,
                        format!("CREATE TRIGGER {qname}"),
                    ));
                    active_ctes.clear();
                    continue;
                }
            }
        }

        // Standalone DML (`SELECT`, `INSERT INTO`, `UPDATE`, `DELETE FROM`, `ALTER TABLE`)
        if is_table_ref_keyword(tok) {
            cursor.next_token();
            let _ = cursor.eat_ident_ci("ONLY");
            if cursor.peek().is_some_and(|t| t.is_ident_ci("TABLE")) {
                cursor.next_token();
                skip_if_not_exists(&mut cursor);
            }
            if let Some((t_name, _, t_span)) = parse_sql_qualified_name(&mut cursor, &index, source)
                && !active_ctes.contains(&t_name.to_ascii_lowercase())
            {
                references.push(SymbolRef::new(
                    file_path,
                    t_name,
                    RefKind::TableRef,
                    t_span,
                    None,
                ));
            }
            continue;
        }

        cursor.next_token();
    }

    FileOutline::new(
        file_path,
        Language::Sql,
        source,
        index.line_count(),
        Vec::new(),
        definitions,
        references,
    )
}

fn skip_if_not_exists(cursor: &mut TokenCursor<'_>) {
    if cursor.eat_ident_ci("IF").is_some() {
        let _ = cursor.eat_ident_ci("NOT");
        let _ = cursor.eat_ident_ci("EXISTS");
    }
}

fn parse_sql_qualified_name(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
) -> Option<(String, String, TextSpan)> {
    let first = cursor.peek()?.clone();
    if first.kind != TokenKind::Ident
        || SQL_STOP_WORDS
            .iter()
            .any(|w| first.text.eq_ignore_ascii_case(w))
    {
        return None;
    }
    cursor.next_token();
    if cursor.eat_kind(TokenKind::Dot).is_some()
        && let Some(second) = cursor.eat_kind(TokenKind::Ident)
    {
        let qname = format!("{}.{}", first.text, second.text);
        let span = index.span(first.start_byte, second.end_byte, source);
        return Some((second.text.clone(), qname, span));
    }
    let span = first.span(index, source);
    Some((first.text.clone(), first.text, span))
}

#[allow(clippy::too_many_arguments)]
fn parse_sql_table_columns(
    cursor: &mut TokenCursor<'_>,
    table_id: SymbolId,
    table_qname: &str,
    file_path: &str,
    index: &LineIndex,
    source: &str,
    end_b: &mut usize,
    references: &mut Vec<SymbolRef>,
) -> Vec<SymbolDef> {
    let mut cols = Vec::new();
    if cursor.eat_kind(TokenKind::LParen).is_none() {
        return cols;
    }
    let mut depth = 1usize;
    let mut item_tokens = Vec::new();

    while let Some(tok) = cursor.next_token() {
        *end_b = tok.end_byte;
        match tok.kind {
            TokenKind::LParen => {
                depth += 1;
                item_tokens.push(tok.clone());
            }
            TokenKind::RParen => {
                depth -= 1;
                if depth == 0 {
                    process_sql_table_item(
                        &item_tokens,
                        table_id,
                        table_qname,
                        file_path,
                        index,
                        source,
                        &mut cols,
                        references,
                    );
                    break;
                }
                item_tokens.push(tok.clone());
            }
            TokenKind::Comma if depth == 1 => {
                process_sql_table_item(
                    &item_tokens,
                    table_id,
                    table_qname,
                    file_path,
                    index,
                    source,
                    &mut cols,
                    references,
                );
                item_tokens.clear();
            }
            _ => item_tokens.push(tok.clone()),
        }
    }
    cols
}

#[allow(clippy::too_many_arguments)]
fn process_sql_table_item(
    tokens: &[crate::code_intel::lexer::LexToken],
    table_id: SymbolId,
    table_qname: &str,
    file_path: &str,
    index: &LineIndex,
    source: &str,
    cols: &mut Vec<SymbolDef>,
    references: &mut Vec<SymbolRef>,
) {
    let Some(first) = tokens.first() else {
        return;
    };

    // Extract `REFERENCES [schema.]target_table` anywhere inside column or table constraint.
    let mut i = 0;
    while i < tokens.len() {
        if tokens[i].is_ident_ci("REFERENCES")
            && let Some(target_first) = tokens.get(i + 1)
            && target_first.kind == TokenKind::Ident
        {
            let target_tok = if tokens.get(i + 2).is_some_and(|t| t.kind == TokenKind::Dot)
                && let Some(t2) = tokens.get(i + 3)
                && t2.kind == TokenKind::Ident
            {
                t2
            } else {
                target_first
            };
            references.push(SymbolRef::new(
                file_path,
                target_tok.text.clone(),
                RefKind::TableRef,
                target_tok.span(index, source),
                Some(table_id),
            ));
        }
        i += 1;
    }

    if first.kind != TokenKind::Ident
        || SQL_CONSTRAINT_HEADS
            .iter()
            .any(|kw| first.text.eq_ignore_ascii_case(kw))
    {
        return;
    }

    let last = tokens.last().unwrap_or(first);
    let span = index.span(first.start_byte, last.end_byte, source);
    let qname = format!("{table_qname}.{}", first.text);
    cols.push(
        SymbolDef::new(
            file_path,
            first.text.clone(),
            qname,
            SymbolKind::Field,
            Visibility::Public,
            span,
            first.span(index, source),
            normalize_signature(span.slice_safe(source)),
        )
        .with_parent(Some(table_id)),
    );
}

fn parse_sql_cte_headers(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    active_ctes: &mut HashSet<String>,
    references: &mut Vec<SymbolRef>,
) {
    loop {
        let Some(cte_name) = cursor.eat_kind(TokenKind::Ident) else {
            break;
        };
        active_ctes.insert(cte_name.text.to_ascii_lowercase());
        if cursor.peek().is_some_and(|t| t.kind == TokenKind::LParen) {
            let _ = cursor.skip_balanced(TokenKind::LParen, TokenKind::RParen);
        }
        let _ = cursor.eat_ident_ci("AS");
        let _ = cursor.eat_ident_ci("MATERIALIZED");
        let _ = cursor.eat_ident_ci("NOT");
        let _ = cursor.eat_ident_ci("MATERIALIZED");
        if cursor.eat_kind(TokenKind::LParen).is_some() {
            let mut depth = 1usize;
            while let Some(tok) = cursor.next_token() {
                match tok.kind {
                    TokenKind::LParen => depth += 1,
                    TokenKind::RParen => {
                        depth -= 1;
                        if depth == 0 {
                            break;
                        }
                    }
                    _ if is_table_ref_keyword(tok) => {
                        if let Some((t_name, _, t_span)) =
                            parse_sql_qualified_name(cursor, index, source)
                            && !active_ctes.contains(&t_name.to_ascii_lowercase())
                        {
                            references.push(SymbolRef::new(
                                file_path,
                                t_name,
                                RefKind::TableRef,
                                t_span,
                                None,
                            ));
                        }
                    }
                    _ => {}
                }
            }
        }
        if cursor.eat_kind(TokenKind::Comma).is_none() {
            break;
        }
    }
}

fn consume_until_semicolon_with_refs(
    cursor: &mut TokenCursor<'_>,
    index: &LineIndex,
    source: &str,
    file_path: &str,
    enclosing: Option<SymbolId>,
    active_ctes: &HashSet<String>,
    references: &mut Vec<SymbolRef>,
) -> usize {
    let mut end_b = 0usize;
    let mut local_ctes = active_ctes.clone();
    while let Some(tok) = cursor.peek() {
        end_b = tok.end_byte;
        if tok.kind == TokenKind::Semicolon {
            cursor.next_token();
            break;
        }
        if tok.is_ident_ci("WITH") {
            cursor.next_token();
            let _ = cursor.eat_ident_ci("RECURSIVE");
            parse_sql_cte_headers(cursor, index, source, file_path, &mut local_ctes, references);
            continue;
        }
        if is_table_ref_keyword(tok) {
            cursor.next_token();
            let _ = cursor.eat_ident_ci("ONLY");
            if let Some((t_name, _, t_span)) = parse_sql_qualified_name(cursor, index, source)
                && !local_ctes.contains(&t_name.to_ascii_lowercase())
            {
                references.push(SymbolRef::new(
                    file_path,
                    t_name,
                    RefKind::TableRef,
                    t_span,
                    enclosing,
                ));
            }
            continue;
        }
        cursor.next_token();
    }
    end_b
}

fn is_table_ref_keyword(tok: &crate::code_intel::lexer::LexToken) -> bool {
    tok.is_ident_ci("FROM")
        || tok.is_ident_ci("JOIN")
        || tok.is_ident_ci("INTO")
        || tok.is_ident_ci("UPDATE")
        || tok.is_ident_ci("ON")
        || tok.is_ident_ci("REFERENCES")
        || tok.is_ident_ci("ALTER")
}
