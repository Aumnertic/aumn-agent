use super::cedar_ast::{
    ActionConstraint, BinaryOp, ConditionClause, ConditionKind, EntityOrSlot, Expr, ExtFunction,
    LiteralValue, PolicyAnnotations, PolicyEffect, PolicyId, PolicySet, PolicyStatement, PolicyVar,
    PrincipalConstraint, ResourceConstraint, SlotId, UnaryOp,
};
use super::cedar_lexer::{CedarLexer, PolicyParseError, SourceSpan, Token, TokenKind, compile_like_pattern};
use super::entity::{EntityTypeName, EntityUid};

/// Recursive-descent and operator-precedence parser for the Cedar-inspired policy DSL.
pub struct CedarParser<'a> {
    source: &'a str,
    tokens: Vec<Token>,
    cursor: usize,
    auto_id_counter: usize,
}

impl<'a> CedarParser<'a> {
    pub fn new(source: &'a str) -> Result<Self, PolicyParseError> {
        let tokens = CedarLexer::tokenize_all(source)?;
        Ok(Self {
            source,
            tokens,
            cursor: 0,
            auto_id_counter: 0,
        })
    }

    /// Parses a complete multi-statement Cedar policy document into a `PolicySet`.
    pub fn parse_policy_set(source: &'a str) -> Result<PolicySet, PolicyParseError> {
        let mut parser = Self::new(source)?;
        let mut set = PolicySet::new();
        while !parser.at_eof() {
            let stmt = parser.parse_statement()?;
            set.add_statement(stmt);
        }
        Ok(set)
    }

    /// Parses a single Cedar policy or template statement.
    pub fn parse_single_policy(source: &'a str) -> Result<PolicyStatement, PolicyParseError> {
        let mut parser = Self::new(source)?;
        let stmt = parser.parse_statement()?;
        if !parser.at_eof() {
            return Err(parser.err_here("unexpected trailing tokens after policy statement"));
        }
        Ok(stmt)
    }

    /// Parses a standalone Cedar expression (used for dynamic filter evaluation and unit tests).
    pub fn parse_expression_str(source: &'a str) -> Result<Expr, PolicyParseError> {
        let mut parser = Self::new(source)?;
        let expr = parser.parse_expr()?;
        if !parser.at_eof() {
            return Err(parser.err_here("unexpected trailing tokens after expression"));
        }
        Ok(expr)
    }

    fn peek(&self) -> &Token {
        self.tokens
            .get(self.cursor)
            .unwrap_or_else(|| self.tokens.last().expect("lexer emits EOF token"))
    }

    fn peek_nth(&self, offset: usize) -> &TokenKind {
        self.tokens
            .get(self.cursor + offset)
            .map(|t| &t.kind)
            .unwrap_or(&TokenKind::Eof)
    }

    fn advance(&mut self) -> Token {
        let tok = self.peek().clone();
        if self.cursor + 1 < self.tokens.len() {
            self.cursor += 1;
        }
        tok
    }

    fn at_eof(&self) -> bool {
        self.peek().kind == TokenKind::Eof
    }

    fn err_at(&self, span: SourceSpan, msg: impl Into<String>) -> PolicyParseError {
        PolicyParseError::new(self.source, span, msg)
    }

    fn err_here(&self, msg: impl Into<String>) -> PolicyParseError {
        self.err_at(self.peek().span, msg)
    }

    fn expect(&mut self, expected: TokenKind) -> Result<Token, PolicyParseError> {
        if self.peek().kind == expected {
            Ok(self.advance())
        } else {
            Err(self.err_here(format!("expected {expected}, found {}", self.peek().kind)))
        }
    }

    fn parse_statement(&mut self) -> Result<PolicyStatement, PolicyParseError> {
        let annotations = self.parse_annotations()?;

        let effect = match self.peek().kind {
            TokenKind::Permit => {
                self.advance();
                PolicyEffect::Permit
            }
            TokenKind::Forbid => {
                self.advance();
                PolicyEffect::Forbid
            }
            _ => {
                return Err(self.err_here(format!(
                    "expected `permit` or `forbid`, found {}",
                    self.peek().kind
                )));
            }
        };

        self.expect(TokenKind::LParen)?;
        let principal = self.parse_principal_constraint()?;
        self.expect(TokenKind::Comma)?;
        let action = self.parse_action_constraint()?;
        self.expect(TokenKind::Comma)?;
        let resource = self.parse_resource_constraint()?;
        if self.peek().kind == TokenKind::Comma {
            self.advance();
        }
        self.expect(TokenKind::RParen)?;

        let mut conditions = Vec::new();
        loop {
            let kind = match self.peek().kind {
                TokenKind::When => {
                    self.advance();
                    ConditionKind::When
                }
                TokenKind::Unless => {
                    self.advance();
                    ConditionKind::Unless
                }
                _ => break,
            };
            self.expect(TokenKind::LBrace)?;
            let expr = self.parse_expr()?;
            self.expect(TokenKind::RBrace)?;
            conditions.push(ConditionClause { kind, expr });
        }

        self.expect(TokenKind::Semicolon)?;

        let id = match annotations.id() {
            Some(explicit) => PolicyId::new(explicit),
            None => {
                let idx = self.auto_id_counter;
                self.auto_id_counter += 1;
                PolicyId::new(format!("policy{idx}"))
            }
        };

        Ok(PolicyStatement {
            id,
            annotations,
            effect,
            principal,
            action,
            resource,
            conditions,
        })
    }

    fn parse_annotations(&mut self) -> Result<PolicyAnnotations, PolicyParseError> {
        let mut annotations = PolicyAnnotations::new();
        while self.peek().kind == TokenKind::At {
            self.advance();
            let key = self.parse_ident_or_keyword_name()?;
            let value = if self.peek().kind == TokenKind::LParen {
                self.advance();
                let (decoded, _, _) = self.expect_string_literal()?;
                self.expect(TokenKind::RParen)?;
                decoded
            } else {
                String::new()
            };
            annotations.insert(key, value);
        }
        Ok(annotations)
    }

    fn parse_principal_constraint(&mut self) -> Result<PrincipalConstraint, PolicyParseError> {
        self.expect(TokenKind::Principal)?;
        match self.peek().kind {
            TokenKind::EqEq => {
                self.advance();
                let target = self.parse_entity_or_slot(SlotId::Principal)?;
                Ok(PrincipalConstraint::Eq(target))
            }
            TokenKind::In => {
                self.advance();
                let target = self.parse_entity_or_slot(SlotId::Principal)?;
                Ok(PrincipalConstraint::In(target))
            }
            TokenKind::Is => {
                self.advance();
                let entity_type = self.parse_entity_type_name()?;
                if self.peek().kind == TokenKind::In {
                    self.advance();
                    let target = self.parse_entity_or_slot(SlotId::Principal)?;
                    Ok(PrincipalConstraint::IsIn(entity_type, target))
                } else {
                    Ok(PrincipalConstraint::Is(entity_type))
                }
            }
            _ => Ok(PrincipalConstraint::Any),
        }
    }

    fn parse_action_constraint(&mut self) -> Result<ActionConstraint, PolicyParseError> {
        self.expect(TokenKind::Action)?;
        match self.peek().kind {
            TokenKind::EqEq => {
                self.advance();
                let uid = self.parse_entity_uid()?;
                Ok(ActionConstraint::Eq(uid))
            }
            TokenKind::In => {
                self.advance();
                if self.peek().kind == TokenKind::LBracket {
                    self.advance();
                    let mut list = Vec::new();
                    if self.peek().kind != TokenKind::RBracket {
                        loop {
                            list.push(self.parse_entity_uid()?);
                            if self.peek().kind == TokenKind::Comma {
                                self.advance();
                                if self.peek().kind == TokenKind::RBracket {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(TokenKind::RBracket)?;
                    Ok(ActionConstraint::In(list))
                } else {
                    let uid = self.parse_entity_uid()?;
                    Ok(ActionConstraint::In(vec![uid]))
                }
            }
            _ => Ok(ActionConstraint::Any),
        }
    }

    fn parse_resource_constraint(&mut self) -> Result<ResourceConstraint, PolicyParseError> {
        self.expect(TokenKind::Resource)?;
        match self.peek().kind {
            TokenKind::EqEq => {
                self.advance();
                let target = self.parse_entity_or_slot(SlotId::Resource)?;
                Ok(ResourceConstraint::Eq(target))
            }
            TokenKind::In => {
                self.advance();
                let target = self.parse_entity_or_slot(SlotId::Resource)?;
                Ok(ResourceConstraint::In(target))
            }
            TokenKind::Is => {
                self.advance();
                let entity_type = self.parse_entity_type_name()?;
                if self.peek().kind == TokenKind::In {
                    self.advance();
                    let target = self.parse_entity_or_slot(SlotId::Resource)?;
                    Ok(ResourceConstraint::IsIn(entity_type, target))
                } else {
                    Ok(ResourceConstraint::Is(entity_type))
                }
            }
            _ => Ok(ResourceConstraint::Any),
        }
    }

    fn parse_entity_or_slot(&mut self, expected_slot: SlotId) -> Result<EntityOrSlot, PolicyParseError> {
        match self.peek().kind {
            TokenKind::SlotPrincipal => {
                let span = self.advance().span;
                if expected_slot != SlotId::Principal {
                    return Err(self.err_at(
                        span,
                        "`?principal` slot may only appear in principal scope constraints",
                    ));
                }
                Ok(EntityOrSlot::Slot(SlotId::Principal))
            }
            TokenKind::SlotResource => {
                let span = self.advance().span;
                if expected_slot != SlotId::Resource {
                    return Err(self.err_at(
                        span,
                        "`?resource` slot may only appear in resource scope constraints",
                    ));
                }
                Ok(EntityOrSlot::Slot(SlotId::Resource))
            }
            _ => Ok(EntityOrSlot::Entity(self.parse_entity_uid()?)),
        }
    }

    fn parse_entity_type_name(&mut self) -> Result<EntityTypeName, PolicyParseError> {
        let start_span = self.peek().span;
        let first = self.parse_type_segment()?;
        let mut segments = vec![first];
        while self.peek().kind == TokenKind::DoubleColon
            && !matches!(self.peek_nth(1), TokenKind::StringLiteral { .. })
        {
            self.advance();
            segments.push(self.parse_type_segment()?);
        }
        EntityTypeName::new(segments)
            .map_err(|e| self.err_at(start_span, format!("invalid entity type: {e}")))
    }

    fn parse_entity_uid(&mut self) -> Result<EntityUid, PolicyParseError> {
        let ty = self.parse_entity_type_name()?;
        self.expect(TokenKind::DoubleColon)?;
        let (id, _, _) = self.expect_string_literal()?;
        Ok(EntityUid::new(ty, id))
    }

    fn parse_type_segment(&mut self) -> Result<String, PolicyParseError> {
        match &self.peek().kind {
            TokenKind::Ident(s) => {
                let out = s.clone();
                self.advance();
                Ok(out)
            }
            TokenKind::Action => {
                self.advance();
                Ok("Action".to_string())
            }
            _ => Err(self.err_here(format!(
                "expected entity type identifier segment, found {}",
                self.peek().kind
            ))),
        }
    }

    fn parse_ident_or_keyword_name(&mut self) -> Result<String, PolicyParseError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::Ident(s) => Ok(s),
            TokenKind::Permit => Ok("permit".to_string()),
            TokenKind::Forbid => Ok("forbid".to_string()),
            TokenKind::Principal => Ok("principal".to_string()),
            TokenKind::Action => Ok("action".to_string()),
            TokenKind::Resource => Ok("resource".to_string()),
            TokenKind::Context => Ok("context".to_string()),
            TokenKind::In => Ok("in".to_string()),
            TokenKind::Is => Ok("is".to_string()),
            TokenKind::Has => Ok("has".to_string()),
            TokenKind::Like => Ok("like".to_string()),
            other => Err(self.err_at(
                tok.span,
                format!("expected attribute or annotation identifier, found {other}"),
            )),
        }
    }

    fn expect_string_literal(&mut self) -> Result<(String, String, SourceSpan), PolicyParseError> {
        let tok = self.advance();
        match tok.kind {
            TokenKind::StringLiteral { decoded, raw_inner } => Ok((decoded, raw_inner, tok.span)),
            other => Err(self.err_at(
                tok.span,
                format!("expected string literal, found {other}"),
            )),
        }
    }

    fn parse_expr(&mut self) -> Result<Expr, PolicyParseError> {
        if self.peek().kind == TokenKind::If {
            self.advance();
            let cond = self.parse_expr()?;
            self.expect(TokenKind::Then)?;
            let then_branch = self.parse_expr()?;
            self.expect(TokenKind::Else)?;
            let else_branch = self.parse_expr()?;
            return Ok(Expr::IfThenElse {
                cond: Box::new(cond),
                then_branch: Box::new(then_branch),
                else_branch: Box::new(else_branch),
            });
        }
        self.parse_or()
    }

    fn parse_or(&mut self) -> Result<Expr, PolicyParseError> {
        let mut left = self.parse_and()?;
        while self.peek().kind == TokenKind::OrOr {
            self.advance();
            let right = self.parse_and()?;
            left = Expr::Binary {
                op: BinaryOp::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<Expr, PolicyParseError> {
        let mut left = self.parse_relation()?;
        while self.peek().kind == TokenKind::AndAnd {
            self.advance();
            let right = self.parse_relation()?;
            left = Expr::Binary {
                op: BinaryOp::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_relation(&mut self) -> Result<Expr, PolicyParseError> {
        let left = self.parse_additive()?;
        match self.peek().kind {
            TokenKind::EqEq
            | TokenKind::NotEq
            | TokenKind::Less
            | TokenKind::LessEq
            | TokenKind::Greater
            | TokenKind::GreaterEq
            | TokenKind::In => {
                let op = match self.advance().kind {
                    TokenKind::EqEq => BinaryOp::Eq,
                    TokenKind::NotEq => BinaryOp::NotEq,
                    TokenKind::Less => BinaryOp::Less,
                    TokenKind::LessEq => BinaryOp::LessEq,
                    TokenKind::Greater => BinaryOp::Greater,
                    TokenKind::GreaterEq => BinaryOp::GreaterEq,
                    TokenKind::In => BinaryOp::In,
                    _ => unreachable!(),
                };
                let right = self.parse_additive()?;
                Ok(Expr::Binary {
                    op,
                    left: Box::new(left),
                    right: Box::new(right),
                })
            }
            TokenKind::Has => {
                self.advance();
                let attr = match &self.peek().kind {
                    TokenKind::StringLiteral { .. } => self.expect_string_literal()?.0,
                    _ => self.parse_ident_or_keyword_name()?,
                };
                Ok(Expr::HasAttr {
                    target: Box::new(left),
                    attr,
                })
            }
            TokenKind::Like => {
                self.advance();
                let (_, raw_inner, str_span) = self.expect_string_literal()?;
                let pattern = compile_like_pattern(self.source, str_span, &raw_inner)?;
                Ok(Expr::Like {
                    target: Box::new(left),
                    pattern,
                })
            }
            TokenKind::Is => {
                self.advance();
                let entity_type = self.parse_entity_type_name()?;
                let in_entity = if self.peek().kind == TokenKind::In {
                    self.advance();
                    Some(Box::new(self.parse_additive()?))
                } else {
                    None
                };
                Ok(Expr::IsType {
                    target: Box::new(left),
                    entity_type,
                    in_entity,
                })
            }
            _ => Ok(left),
        }
    }

    fn parse_additive(&mut self) -> Result<Expr, PolicyParseError> {
        let mut left = self.parse_multiplicative()?;
        while matches!(self.peek().kind, TokenKind::Plus | TokenKind::Minus) {
            let op = match self.advance().kind {
                TokenKind::Plus => BinaryOp::Add,
                TokenKind::Minus => BinaryOp::Sub,
                _ => unreachable!(),
            };
            let right = self.parse_multiplicative()?;
            left = Expr::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self) -> Result<Expr, PolicyParseError> {
        let mut left = self.parse_unary()?;
        while self.peek().kind == TokenKind::Star {
            self.advance();
            let right = self.parse_unary()?;
            left = Expr::Binary {
                op: BinaryOp::Mul,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<Expr, PolicyParseError> {
        match self.peek().kind {
            TokenKind::Bang => {
                self.advance();
                let inner = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Not,
                    expr: Box::new(inner),
                })
            }
            TokenKind::Minus => {
                self.advance();
                if let TokenKind::IntLiteral(val) = self.peek().kind {
                    self.advance();
                    return Ok(Expr::Literal(LiteralValue::Long(-val)));
                }
                let inner = self.parse_unary()?;
                Ok(Expr::Unary {
                    op: UnaryOp::Neg,
                    expr: Box::new(inner),
                })
            }
            _ => self.parse_postfix(),
        }
    }

    fn parse_postfix(&mut self) -> Result<Expr, PolicyParseError> {
        let mut expr = self.parse_primary()?;
        loop {
            match self.peek().kind {
                TokenKind::Dot => {
                    self.advance();
                    let member_span = self.peek().span;
                    let member = self.parse_ident_or_keyword_name()?;
                    if self.peek().kind == TokenKind::LParen {
                        let args = self.parse_arg_list()?;
                        expr = self.build_method_call(member_span, expr, &member, args)?;
                    } else {
                        expr = Expr::GetAttr {
                            target: Box::new(expr),
                            attr: member,
                        };
                    }
                }
                TokenKind::LBracket => {
                    self.advance();
                    let (attr, _, _) = self.expect_string_literal()?;
                    self.expect(TokenKind::RBracket)?;
                    expr = Expr::GetAttr {
                        target: Box::new(expr),
                        attr,
                    };
                }
                _ => break,
            }
        }
        Ok(expr)
    }

    fn parse_primary(&mut self) -> Result<Expr, PolicyParseError> {
        match &self.peek().kind {
            TokenKind::True => {
                self.advance();
                Ok(Expr::Literal(LiteralValue::Bool(true)))
            }
            TokenKind::False => {
                self.advance();
                Ok(Expr::Literal(LiteralValue::Bool(false)))
            }
            TokenKind::IntLiteral(n) => {
                let val = *n;
                self.advance();
                Ok(Expr::Literal(LiteralValue::Long(val)))
            }
            TokenKind::StringLiteral { .. } => {
                let (s, _, _) = self.expect_string_literal()?;
                Ok(Expr::Literal(LiteralValue::String(s)))
            }
            TokenKind::Principal => {
                self.advance();
                Ok(Expr::Var(PolicyVar::Principal))
            }
            TokenKind::Action => {
                if self.peek_nth(1) == &TokenKind::DoubleColon {
                    let uid = self.parse_entity_uid()?;
                    Ok(Expr::Literal(LiteralValue::EntityUid(uid)))
                } else {
                    self.advance();
                    Ok(Expr::Var(PolicyVar::Action))
                }
            }
            TokenKind::Resource => {
                self.advance();
                Ok(Expr::Var(PolicyVar::Resource))
            }
            TokenKind::Context => {
                self.advance();
                Ok(Expr::Var(PolicyVar::Context))
            }
            TokenKind::SlotPrincipal => {
                self.advance();
                Ok(Expr::Slot(SlotId::Principal))
            }
            TokenKind::SlotResource => {
                self.advance();
                Ok(Expr::Slot(SlotId::Resource))
            }
            TokenKind::LParen => {
                self.advance();
                let inner = self.parse_expr()?;
                self.expect(TokenKind::RParen)?;
                Ok(inner)
            }
            TokenKind::LBracket => {
                self.advance();
                let mut items = Vec::new();
                if self.peek().kind != TokenKind::RBracket {
                    loop {
                        items.push(self.parse_expr()?);
                        if self.peek().kind == TokenKind::Comma {
                            self.advance();
                            if self.peek().kind == TokenKind::RBracket {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                self.expect(TokenKind::RBracket)?;
                Ok(Expr::SetLiteral(items))
            }
            TokenKind::LBrace => {
                self.advance();
                let mut fields = Vec::new();
                if self.peek().kind != TokenKind::RBrace {
                    loop {
                        let key = match &self.peek().kind {
                            TokenKind::StringLiteral { .. } => self.expect_string_literal()?.0,
                            _ => self.parse_ident_or_keyword_name()?,
                        };
                        self.expect(TokenKind::Colon)?;
                        let val = self.parse_expr()?;
                        fields.push((key, val));
                        if self.peek().kind == TokenKind::Comma {
                            self.advance();
                            if self.peek().kind == TokenKind::RBrace {
                                break;
                            }
                        } else {
                            break;
                        }
                    }
                }
                self.expect(TokenKind::RBrace)?;
                Ok(Expr::RecordLiteral(fields))
            }
            TokenKind::Ident(_) => {
                if self.peek_nth(1) == &TokenKind::LParen {
                    let fn_span = self.peek().span;
                    let TokenKind::Ident(fn_name) = self.advance().kind else {
                        unreachable!()
                    };
                    let args = self.parse_arg_list()?;
                    let func = match fn_name.as_str() {
                        "ip" => ExtFunction::Ip,
                        "decimal" => ExtFunction::Decimal,
                        other => {
                            return Err(self.err_at(
                                fn_span,
                                format!("unknown extension constructor `{other}(...)`"),
                            ));
                        }
                    };
                    Ok(Expr::ExtCall { func, args })
                } else {
                    let uid = self.parse_entity_uid()?;
                    Ok(Expr::Literal(LiteralValue::EntityUid(uid)))
                }
            }
            _ => Err(self.err_here(format!(
                "expected expression primary, found {}",
                self.peek().kind
            ))),
        }
    }

    fn parse_arg_list(&mut self) -> Result<Vec<Expr>, PolicyParseError> {
        self.expect(TokenKind::LParen)?;
        let mut args = Vec::new();
        if self.peek().kind != TokenKind::RParen {
            loop {
                args.push(self.parse_expr()?);
                if self.peek().kind == TokenKind::Comma {
                    self.advance();
                    if self.peek().kind == TokenKind::RParen {
                        break;
                    }
                } else {
                    break;
                }
            }
        }
        self.expect(TokenKind::RParen)?;
        Ok(args)
    }

    fn build_method_call(
        &self,
        span: SourceSpan,
        receiver: Expr,
        method: &str,
        mut args: Vec<Expr>,
    ) -> Result<Expr, PolicyParseError> {
        match method {
            "hasTag" => {
                if args.len() != 1 {
                    return Err(self.err_at(span, "`hasTag` expects exactly 1 argument"));
                }
                Ok(Expr::HasTag {
                    target: Box::new(receiver),
                    tag: Box::new(args.remove(0)),
                })
            }
            "getTag" => {
                if args.len() != 1 {
                    return Err(self.err_at(span, "`getTag` expects exactly 1 argument"));
                }
                Ok(Expr::GetTag {
                    target: Box::new(receiver),
                    tag: Box::new(args.remove(0)),
                })
            }
            _ => {
                let func = match method {
                    "contains" => ExtFunction::Contains,
                    "containsAll" => ExtFunction::ContainsAll,
                    "containsAny" => ExtFunction::ContainsAny,
                    "isEmpty" => ExtFunction::IsEmpty,
                    "startsWith" => ExtFunction::StartsWith,
                    "endsWith" => ExtFunction::EndsWith,
                    "isIpv4" => ExtFunction::IsIpv4,
                    "isIpv6" => ExtFunction::IsIpv6,
                    "isLoopback" => ExtFunction::IsLoopback,
                    "isMulticast" => ExtFunction::IsMulticast,
                    "isInRange" => ExtFunction::IsInRange,
                    "lessThan" => ExtFunction::DecimalLessThan,
                    "lessThanOrEqual" => ExtFunction::DecimalLessThanOrEqual,
                    "greaterThan" => ExtFunction::DecimalGreaterThan,
                    "greaterThanOrEqual" => ExtFunction::DecimalGreaterThanOrEqual,
                    other => {
                        return Err(self.err_at(
                            span,
                            format!("unsupported method `.{other}(...)` in policy expression"),
                        ));
                    }
                };
                let mut full_args = Vec::with_capacity(args.len() + 1);
                full_args.push(receiver);
                full_args.extend(args);
                Ok(Expr::ExtCall {
                    func,
                    args: full_args,
                })
            }
        }
    }
}
