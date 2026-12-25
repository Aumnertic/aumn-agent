//! Recursive-Descent Statement & Pratt Precedence Expression Parser for CodeAct.

use crate::mcp_hub::codeact::ast::{BinaryOp, Expr, Program, SourceSpan, Stmt, UnaryOp};
use crate::mcp_hub::codeact::lexer::{SpannedToken, TokenKind, tokenize_codeact};

/// Compiles raw CodeAct DSL source code into a validated `Program` AST.
pub fn parse_codeact_program(source: &str) -> Result<Program, String> {
    let tokens = tokenize_codeact(source)
        .map_err(|(span, msg)| span.format_diagnostic(source, &msg))?;
    let mut parser = Parser {
        source,
        tokens,
        idx: 0,
    };
    let statements = parser.parse_stmt_sequence(false)?;
    Ok(Program { statements })
}

struct Parser<'a> {
    source: &'a str,
    tokens: Vec<SpannedToken>,
    idx: usize,
}

impl<'a> Parser<'a> {
    fn parse_stmt_sequence(&mut self, until_rbrace: bool) -> Result<Vec<Stmt>, String> {
        let mut stmts = Vec::new();
        while !self.is_at_end() {
            if until_rbrace && self.check(&TokenKind::RBrace) {
                break;
            }
            if self.eat(&TokenKind::Semi) {
                continue;
            }
            stmts.push(self.parse_stmt()?);
            let _ = self.eat(&TokenKind::Semi);
        }
        Ok(stmts)
    }

    fn parse_block(&mut self) -> Result<Vec<Stmt>, String> {
        self.expect(&TokenKind::LBrace, "expected `{` to open block")?;
        let body = self.parse_stmt_sequence(true)?;
        self.expect(&TokenKind::RBrace, "expected `}` to close block")?;
        Ok(body)
    }

    fn parse_stmt(&mut self) -> Result<Stmt, String> {
        let start = self.current_span();
        match &self.peek().kind {
            TokenKind::Let => self.parse_let_stmt(),
            TokenKind::If => self.parse_if_stmt(),
            TokenKind::For => self.parse_for_stmt(),
            TokenKind::Parallel if self.peek_next_kind() == Some(&TokenKind::For) => {
                self.parse_parallel_for_stmt(None)
            }
            TokenKind::Try => self.parse_try_catch_stmt(),
            TokenKind::Assert => self.parse_assert_stmt(),
            TokenKind::Return => {
                self.advance();
                if self.check(&TokenKind::Semi)
                    || self.check(&TokenKind::RBrace)
                    || self.is_at_end()
                {
                    Ok(Stmt::Return {
                        value: None,
                        span: start,
                    })
                } else {
                    let v = self.parse_expr(0)?;
                    let span = start.merge(v.span());
                    Ok(Stmt::Return {
                        value: Some(v),
                        span,
                    })
                }
            }
            TokenKind::Ident(_) if self.peek_next_kind() == Some(&TokenKind::Eq) => {
                let name = self.expect_ident("assignment target")?;
                self.expect(&TokenKind::Eq, "expected `=`")?;
                let value = self.parse_expr(0)?;
                let span = start.merge(value.span());
                Ok(Stmt::Assign { name, value, span })
            }
            _ => {
                let expr = self.parse_expr(0)?;
                let span = expr.span();
                Ok(Stmt::ExprStmt { expr, span })
            }
        }
    }

    fn parse_let_stmt(&mut self) -> Result<Stmt, String> {
        let start = self.advance().span;
        let mutable = self.eat(&TokenKind::Mut);
        let name = self.expect_ident("variable name after `let`")?;
        self.expect(&TokenKind::Eq, "expected `=` in `let` binding")?;
        if self.check(&TokenKind::Parallel) && self.peek_next_kind() == Some(&TokenKind::For) {
            return self.parse_parallel_for_stmt(Some(name));
        }
        let value = self.parse_expr(0)?;
        let span = start.merge(value.span());
        Ok(Stmt::Let {
            name,
            mutable,
            value,
            span,
        })
    }

    fn parse_if_stmt(&mut self) -> Result<Stmt, String> {
        let start = self.advance().span;
        let cond = self.parse_expr(0)?;
        let then_body = self.parse_block()?;
        let else_body = if self.eat(&TokenKind::Else) {
            if self.check(&TokenKind::If) {
                Some(vec![self.parse_if_stmt()?])
            } else {
                Some(self.parse_block()?)
            }
        } else {
            None
        };
        let span = start.merge(self.prev_span());
        Ok(Stmt::If {
            cond,
            then_body,
            else_body,
            span,
        })
    }

    fn parse_for_stmt(&mut self) -> Result<Stmt, String> {
        let start = self.advance().span;
        let item_var = self.expect_ident("loop variable after `for`")?;
        let index_var = if self.eat(&TokenKind::Comma) {
            Some(self.expect_ident("index variable after `,` in `for`")?)
        } else {
            None
        };
        self.expect(&TokenKind::In, "expected `in` inside `for` header")?;
        let iterable = self.parse_expr(0)?;
        let body = self.parse_block()?;
        let span = start.merge(self.prev_span());
        Ok(Stmt::For {
            item_var,
            index_var,
            iterable,
            body,
            span,
        })
    }

    fn parse_parallel_for_stmt(&mut self, out_binding: Option<String>) -> Result<Stmt, String> {
        let start = self.advance().span; // `parallel`
        self.expect(&TokenKind::For, "expected `for` after `parallel`")?;
        let item_var = self.expect_ident("loop variable in `parallel for`")?;
        self.expect(&TokenKind::In, "expected `in` in `parallel for`")?;
        let iterable = self.parse_expr(0)?;
        let body = self.parse_block()?;
        let span = start.merge(self.prev_span());
        Ok(Stmt::ParallelFor {
            item_var,
            iterable,
            body,
            out_binding,
            span,
        })
    }

    fn parse_try_catch_stmt(&mut self) -> Result<Stmt, String> {
        let start = self.advance().span;
        let try_body = self.parse_block()?;
        self.expect(&TokenKind::Catch, "expected `catch` block after `try`")?;
        let err_var = if self.eat(&TokenKind::LParen) {
            let v = self.expect_ident("catch error identifier")?;
            self.expect(&TokenKind::RParen, "expected `)` after catch variable")?;
            v
        } else {
            self.expect_ident("catch error identifier")?
        };
        let catch_body = self.parse_block()?;
        let span = start.merge(self.prev_span());
        Ok(Stmt::TryCatch {
            try_body,
            err_var,
            catch_body,
            span,
        })
    }

    fn parse_assert_stmt(&mut self) -> Result<Stmt, String> {
        let start = self.advance().span;
        let has_parens = self.eat(&TokenKind::LParen);
        let cond = self.parse_expr(0)?;
        let message = if self.eat(&TokenKind::Comma) {
            match &self.peek().kind {
                TokenKind::Str(s) => {
                    let msg = s.clone();
                    self.advance();
                    Some(msg)
                }
                _ => return Err(self.err_here("assert message must be a string literal")),
            }
        } else {
            None
        };
        if has_parens {
            self.expect(&TokenKind::RParen, "expected `)` closing `assert(...)`")?;
        }
        let span = start.merge(self.prev_span());
        Ok(Stmt::Assert {
            cond,
            message,
            span,
        })
    }

    fn parse_expr(&mut self, min_bp: u8) -> Result<Expr, String> {
        let mut lhs = self.parse_prefix()?;

        loop {
            lhs = self.parse_postfix_chain(lhs)?;

            let Some((op_kind, l_bp, r_bp)) = self.peek_infix_op() else {
                break;
            };
            if l_bp < min_bp {
                break;
            }
            self.advance();

            if op_kind == InfixOp::Pipe {
                let rhs = self.parse_expr(r_bp)?;
                let span = lhs.span().merge(rhs.span());
                lhs = Expr::Pipe {
                    input: Box::new(lhs),
                    stage: Box::new(rhs),
                    span,
                };
            } else if let InfixOp::Binary(bin_op) = op_kind {
                let rhs = self.parse_expr(r_bp)?;
                let span = lhs.span().merge(rhs.span());
                lhs = Expr::Binary {
                    op: bin_op,
                    left: Box::new(lhs),
                    right: Box::new(rhs),
                    span,
                };
            }
        }

        Ok(lhs)
    }

    fn parse_prefix(&mut self) -> Result<Expr, String> {
        let tok = self.peek().clone();
        match tok.kind {
            TokenKind::Null => {
                self.advance();
                Ok(Expr::Null(tok.span))
            }
            TokenKind::True => {
                self.advance();
                Ok(Expr::Bool(true, tok.span))
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr::Bool(false, tok.span))
            }
            TokenKind::Int(n) => {
                self.advance();
                Ok(Expr::Int(n, tok.span))
            }
            TokenKind::Float(f) => {
                self.advance();
                Ok(Expr::Float(f, tok.span))
            }
            TokenKind::Str(s) => {
                self.advance();
                Ok(Expr::Str(s, tok.span))
            }
            TokenKind::Bang => {
                self.advance();
                let inner = self.parse_expr(19)?;
                let span = tok.span.merge(inner.span());
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(inner),
                    span,
                })
            }
            TokenKind::Minus => {
                self.advance();
                let inner = self.parse_expr(19)?;
                let span = tok.span.merge(inner.span());
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(inner),
                    span,
                })
            }
            TokenKind::LParen => {
                self.advance();
                let inner = self.parse_expr(0)?;
                self.expect(&TokenKind::RParen, "expected `)`")?;
                Ok(inner)
            }
            TokenKind::LBracket => self.parse_list_literal(),
            TokenKind::LBrace => self.parse_map_literal(),
            TokenKind::Bar | TokenKind::OrOr => self.parse_lambda_literal(),
            TokenKind::Parallel => self.parse_parallel_list(),
            TokenKind::Tool => self.parse_qualified_tool_call(),
            TokenKind::Ident(name) => {
                self.advance();
                if self.eat(&TokenKind::LParen) {
                    let args = self.parse_comma_exprs(&TokenKind::RParen)?;
                    let span = tok.span.merge(self.prev_span());
                    Ok(Expr::Call {
                        callee: name,
                        args,
                        span,
                    })
                } else {
                    Ok(Expr::Ident(name, tok.span))
                }
            }
            _ => Err(self.err_here(&format!("unexpected token `{:?}` in expression", tok.kind))),
        }
    }

    fn parse_postfix_chain(&mut self, mut expr: Expr) -> Result<Expr, String> {
        loop {
            if self.eat(&TokenKind::Dot) {
                let field = self.expect_ident_or_keyword("property name after `.`")?;
                let span = expr.span().merge(self.prev_span());
                expr = Expr::Member {
                    target: Box::new(expr),
                    field,
                    optional: false,
                    span,
                };
            } else if self.eat(&TokenKind::QuestionDot) {
                let field = self.expect_ident_or_keyword("property name after `?.`")?;
                let span = expr.span().merge(self.prev_span());
                expr = Expr::Member {
                    target: Box::new(expr),
                    field,
                    optional: true,
                    span,
                };
            } else if self.eat(&TokenKind::LBracket) {
                let index = self.parse_expr(0)?;
                let end = self.expect(&TokenKind::RBracket, "expected `]`")?.span;
                let span = expr.span().merge(end);
                expr = Expr::Index {
                    target: Box::new(expr),
                    index: Box::new(index),
                    span,
                };
            } else if let TokenKind::JsonPath(path) = self.peek().kind.clone() {
                let p_span = self.advance().span;
                let span = expr.span().merge(p_span);
                expr = Expr::JsonPath {
                    target: Box::new(expr),
                    path,
                    span,
                };
            } else {
                break;
            }
        }
        Ok(expr)
    }

    fn parse_qualified_tool_call(&mut self) -> Result<Expr, String> {
        let start = self.advance().span; // `tool`
        self.expect(&TokenKind::ColonColon, "expected `::` after `tool`")?;
        let tool_name = self.expect_ident_or_keyword("tool alias after `tool::`")?;
        self.expect(&TokenKind::LParen, "expected `(` for tool arguments")?;
        let args = if self.check(&TokenKind::RParen) {
            Expr::Map(Vec::new(), self.current_span())
        } else {
            self.parse_expr(0)?
        };
        let end = self
            .expect(&TokenKind::RParen, "expected `)` closing tool call")?
            .span;
        Ok(Expr::ToolCall {
            tool_name,
            args: Box::new(args),
            span: start.merge(end),
        })
    }

    fn parse_parallel_list(&mut self) -> Result<Expr, String> {
        let start = self.advance().span;
        self.expect(&TokenKind::LBracket, "expected `[` after `parallel`")?;
        let branches = self.parse_comma_exprs(&TokenKind::RBracket)?;
        let span = start.merge(self.prev_span());
        Ok(Expr::ParallelList { branches, span })
    }

    fn parse_lambda_literal(&mut self) -> Result<Expr, String> {
        let start = self.current_span();
        let mut params = Vec::new();
        if self.eat(&TokenKind::OrOr) {
            // Zero-argument closure `|| expr`
        } else {
            self.expect(&TokenKind::Bar, "expected `|` starting lambda")?;
            if !self.check(&TokenKind::Bar) {
                loop {
                    params.push(self.expect_ident("lambda parameter")?);
                    if !self.eat(&TokenKind::Comma) {
                        break;
                    }
                }
            }
            self.expect(&TokenKind::Bar, "expected closing `|` for lambda parameters")?;
        }

        let _ = self.eat(&TokenKind::FatArrow);
        let body = if self.check(&TokenKind::LBrace) {
            self.parse_block()?
        } else {
            let expr = self.parse_expr(2)?;
            let sp = expr.span();
            vec![Stmt::Return {
                value: Some(expr),
                span: sp,
            }]
        };
        let span = start.merge(self.prev_span());
        Ok(Expr::Lambda { params, body, span })
    }

    fn parse_list_literal(&mut self) -> Result<Expr, String> {
        let start = self.advance().span;
        let items = self.parse_comma_exprs(&TokenKind::RBracket)?;
        let span = start.merge(self.prev_span());
        Ok(Expr::List(items, span))
    }

    fn parse_map_literal(&mut self) -> Result<Expr, String> {
        let start = self.advance().span;
        let mut pairs = Vec::new();
        while !self.check(&TokenKind::RBrace) && !self.is_at_end() {
            let key = match &self.peek().kind {
                TokenKind::Str(s) => {
                    let k = s.clone();
                    self.advance();
                    k
                }
                _ => self.expect_ident_or_keyword("object property key")?,
            };
            self.expect(&TokenKind::Colon, "expected `:` after object key")?;
            let val = self.parse_expr(0)?;
            pairs.push((key, val));
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        let end = self
            .expect(&TokenKind::RBrace, "expected `}` closing object literal")?
            .span;
        Ok(Expr::Map(pairs, start.merge(end)))
    }

    fn parse_comma_exprs(&mut self, closing: &TokenKind) -> Result<Vec<Expr>, String> {
        let mut items = Vec::new();
        while !self.check(closing) && !self.is_at_end() {
            items.push(self.parse_expr(0)?);
            if !self.eat(&TokenKind::Comma) {
                break;
            }
        }
        self.expect(closing, "expected closing delimiter")?;
        Ok(items)
    }

    fn peek_infix_op(&self) -> Option<(InfixOp, u8, u8)> {
        match &self.peek().kind {
            TokenKind::PipeGt => Some((InfixOp::Pipe, 1, 2)),
            TokenKind::DoubleQuest => Some((InfixOp::Binary(BinaryOp::NullCoalesce), 3, 4)),
            TokenKind::OrOr => Some((InfixOp::Binary(BinaryOp::Or), 5, 6)),
            TokenKind::AndAnd => Some((InfixOp::Binary(BinaryOp::And), 7, 8)),
            TokenKind::EqEq => Some((InfixOp::Binary(BinaryOp::Eq), 9, 10)),
            TokenKind::BangEq => Some((InfixOp::Binary(BinaryOp::Ne), 9, 10)),
            TokenKind::Lt => Some((InfixOp::Binary(BinaryOp::Lt), 11, 12)),
            TokenKind::LtEq => Some((InfixOp::Binary(BinaryOp::Le), 11, 12)),
            TokenKind::Gt => Some((InfixOp::Binary(BinaryOp::Gt), 11, 12)),
            TokenKind::GtEq => Some((InfixOp::Binary(BinaryOp::Ge), 11, 12)),
            TokenKind::DotDot => Some((InfixOp::Binary(BinaryOp::Range), 13, 14)),
            TokenKind::Plus => Some((InfixOp::Binary(BinaryOp::Add), 15, 16)),
            TokenKind::Minus => Some((InfixOp::Binary(BinaryOp::Sub), 15, 16)),
            TokenKind::Star => Some((InfixOp::Binary(BinaryOp::Mul), 17, 18)),
            TokenKind::Slash => Some((InfixOp::Binary(BinaryOp::Div), 17, 18)),
            TokenKind::Percent => Some((InfixOp::Binary(BinaryOp::Rem), 17, 18)),
            _ => None,
        }
    }

    fn peek(&self) -> &SpannedToken {
        &self.tokens[self.idx.min(self.tokens.len() - 1)]
    }

    fn peek_next_kind(&self) -> Option<&TokenKind> {
        self.tokens.get(self.idx + 1).map(|t| &t.kind)
    }

    fn is_at_end(&self) -> bool {
        matches!(self.peek().kind, TokenKind::Eof)
    }

    fn check(&self, kind: &TokenKind) -> bool {
        &self.peek().kind == kind
    }

    fn eat(&mut self, kind: &TokenKind) -> bool {
        if self.check(kind) {
            self.advance();
            true
        } else {
            false
        }
    }

    fn advance(&mut self) -> SpannedToken {
        let tok = self.peek().clone();
        if self.idx + 1 < self.tokens.len() {
            self.idx += 1;
        }
        tok
    }

    fn expect(&mut self, kind: &TokenKind, msg: &str) -> Result<SpannedToken, String> {
        if self.check(kind) {
            Ok(self.advance())
        } else {
            Err(self.err_here(msg))
        }
    }

    fn expect_ident(&mut self, context: &str) -> Result<String, String> {
        match &self.peek().kind {
            TokenKind::Ident(s) => {
                let out = s.clone();
                self.advance();
                Ok(out)
            }
            _ => Err(self.err_here(&format!("expected {context}"))),
        }
    }

    fn expect_ident_or_keyword(&mut self, context: &str) -> Result<String, String> {
        let name = match &self.peek().kind {
            TokenKind::Ident(s) => Some(s.clone()),
            TokenKind::Tool => Some("tool".into()),
            TokenKind::In => Some("in".into()),
            TokenKind::For => Some("for".into()),
            TokenKind::If => Some("if".into()),
            TokenKind::Try => Some("try".into()),
            _ => None,
        };
        if let Some(s) = name {
            self.advance();
            Ok(s)
        } else {
            Err(self.err_here(&format!("expected {context}")))
        }
    }

    fn current_span(&self) -> SourceSpan {
        self.peek().span
    }

    fn prev_span(&self) -> SourceSpan {
        self.tokens[self.idx.saturating_sub(1)].span
    }

    fn err_here(&self, message: &str) -> String {
        self.current_span().format_diagnostic(self.source, message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum InfixOp {
    Pipe,
    Binary(BinaryOp),
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_parallel_for_pipes_lambdas_and_static_tool_references() {
        let src = r#"
            let repos = ["a/one", "a/two"];
            let summaries = parallel for r in repos {
                let issues = tool::github_list_issues({ repo: r })$..items;
                return issues |> filter(|x| x.open) |> take(3);
            };
            return summaries;
        "#;
        let prog = parse_codeact_program(src).unwrap();
        assert_eq!(prog.statements.len(), 3);
        assert!(prog.referenced_tools().contains("github_list_issues"));
    }
}
