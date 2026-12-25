use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workflow_graph::error::{ExecutionError, TopologyError, WorkflowError, WorkflowResult};
use crate::workflow_graph::registry::{
    ConditionalRouter, RouteSelection,
};
use crate::workflow_graph::state_store::GraphStateView;

/// Maximum AST recursion depth permitted during expression parsing and evaluation.
pub const MAX_EXPR_DEPTH: usize = 32;
/// Maximum AST node visits permitted in a single evaluation pass to prevent DoS.
pub const MAX_EXPR_EVAL_STEPS: usize = 1_024;

#[derive(Debug, Clone, PartialEq)]
enum Token {
    Ident(String),
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    Null,
    Dot,
    Comma,
    Question,
    Colon,
    LParen,
    RParen,
    LBracket,
    RBracket,
    Plus,
    Minus,
    Star,
    Slash,
    Percent,
    Bang,
    EqEq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    AndAnd,
    OrOr,
    In,
    Contains,
    StartsWith,
    EndsWith,
}

/// Path segment used to traverse nested `GraphStateView` JSON channels (`a.b[0]["key"]`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PathStep {
    Field(String),
    Index(usize),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum UnaryOperator {
    Not,
    Negate,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum BinaryOperator {
    Add,
    Sub,
    Mul,
    Div,
    Rem,
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    And,
    Or,
    In,
    Contains,
    StartsWith,
    EndsWith,
}

/// Pure, side-effect-free expression AST evaluated against `GraphStateView`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ExprNode {
    Literal(Value),
    ChannelPath(Vec<PathStep>),
    ArrayLiteral(Vec<ExprNode>),
    Unary {
        op: UnaryOperator,
        operand: Box<ExprNode>,
    },
    Binary {
        op: BinaryOperator,
        left: Box<ExprNode>,
        right: Box<ExprNode>,
    },
    Conditional {
        condition: Box<ExprNode>,
        then_branch: Box<ExprNode>,
        else_branch: Box<ExprNode>,
    },
    BuiltinCall {
        name: String,
        args: Vec<ExprNode>,
    },
}

/// Compiled routing/transformation expression with original source preserved for diagnostics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledExpression {
    source: String,
    ast: ExprNode,
}

impl CompiledExpression {
    pub fn compile(source: impl Into<String>) -> WorkflowResult<Self> {
        let src = source.into();
        let tokens = tokenize(&src)?;
        let mut parser = Parser {
            tokens: &tokens,
            pos: 0,
            source: &src,
        };
        let ast = parser.parse_expr(0)?;
        if parser.pos < parser.tokens.len() {
            return Err(TopologyError::InvalidIdentifier {
                kind: "routing_expression".to_owned(),
                value: src.clone(),
                reason: format!("unexpected trailing token `{:?}`", parser.tokens[parser.pos]),
            }
            .into());
        }
        Ok(Self { source: src, ast })
    }

    pub fn source(&self) -> &str {
        &self.source
    }

    pub fn ast(&self) -> &ExprNode {
        &self.ast
    }

    pub fn evaluate(&self, view: &GraphStateView) -> WorkflowResult<Value> {
        let mut budget = MAX_EXPR_EVAL_STEPS;
        eval_node(&self.ast, view, 0, &mut budget)
    }

    pub fn evaluate_bool(&self, view: &GraphStateView) -> WorkflowResult<bool> {
        let val = self.evaluate(view)?;
        Ok(is_truthy(&val))
    }
}

fn tokenize(input: &str) -> WorkflowResult<Vec<Token>> {
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < chars.len() {
        let ch = chars[i];
        if ch.is_ascii_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '.' => {
                out.push(Token::Dot);
                i += 1;
            }
            ',' => {
                out.push(Token::Comma);
                i += 1;
            }
            '?' => {
                out.push(Token::Question);
                i += 1;
            }
            ':' => {
                out.push(Token::Colon);
                i += 1;
            }
            '(' => {
                out.push(Token::LParen);
                i += 1;
            }
            ')' => {
                out.push(Token::RParen);
                i += 1;
            }
            '[' => {
                out.push(Token::LBracket);
                i += 1;
            }
            ']' => {
                out.push(Token::RBracket);
                i += 1;
            }
            '+' => {
                out.push(Token::Plus);
                i += 1;
            }
            '-' => {
                out.push(Token::Minus);
                i += 1;
            }
            '*' => {
                out.push(Token::Star);
                i += 1;
            }
            '/' => {
                out.push(Token::Slash);
                i += 1;
            }
            '%' => {
                out.push(Token::Percent);
                i += 1;
            }
            '=' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                out.push(Token::EqEq);
                i += 2;
            }
            '!' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                out.push(Token::NotEq);
                i += 2;
            }
            '!' => {
                out.push(Token::Bang);
                i += 1;
            }
            '<' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                out.push(Token::LtEq);
                i += 2;
            }
            '<' => {
                out.push(Token::Lt);
                i += 1;
            }
            '>' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                out.push(Token::GtEq);
                i += 2;
            }
            '>' => {
                out.push(Token::Gt);
                i += 1;
            }
            '&' if i + 1 < chars.len() && chars[i + 1] == '&' => {
                out.push(Token::AndAnd);
                i += 2;
            }
            '|' if i + 1 < chars.len() && chars[i + 1] == '|' => {
                out.push(Token::OrOr);
                i += 2;
            }
            '"' | '\'' => {
                let quote = ch;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < chars.len() {
                    let c = chars[i];
                    if c == '\\' && i + 1 < chars.len() {
                        let next = chars[i + 1];
                        match next {
                            'n' => s.push('\n'),
                            't' => s.push('\t'),
                            'r' => s.push('\r'),
                            other => s.push(other),
                        }
                        i += 2;
                        continue;
                    }
                    if c == quote {
                        closed = true;
                        i += 1;
                        break;
                    }
                    s.push(c);
                    i += 1;
                }
                if !closed {
                    return Err(expr_syntax_err(input, "unterminated string literal"));
                }
                out.push(Token::Str(s));
            }
            c if c.is_ascii_digit() => {
                let start = i;
                let mut is_float = false;
                while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                    if chars[i] == '.' {
                        if is_float {
                            break;
                        }
                        is_float = true;
                    }
                    i += 1;
                }
                let slice: String = chars[start..i].iter().collect();
                if is_float {
                    let f: f64 = slice
                        .parse()
                        .map_err(|_| expr_syntax_err(input, "invalid float literal"))?;
                    out.push(Token::Float(f));
                } else {
                    let n: i64 = slice
                        .parse()
                        .map_err(|_| expr_syntax_err(input, "invalid integer literal"))?;
                    out.push(Token::Int(n));
                }
            }
            c if c.is_ascii_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_ascii_alphanumeric() || chars[i] == '_')
                {
                    i += 1;
                }
                let ident: String = chars[start..i].iter().collect();
                let tok = match ident.as_str() {
                    "true" => Token::Bool(true),
                    "false" => Token::Bool(false),
                    "null" | "None" => Token::Null,
                    "and" => Token::AndAnd,
                    "or" => Token::OrOr,
                    "not" => Token::Bang,
                    "in" => Token::In,
                    "contains" => Token::Contains,
                    "starts_with" => Token::StartsWith,
                    "ends_with" => Token::EndsWith,
                    _ => Token::Ident(ident),
                };
                out.push(tok);
            }
            other => {
                return Err(expr_syntax_err(
                    input,
                    &format!("unexpected character `{other}`"),
                ));
            }
        }
    }
    Ok(out)
}

fn expr_syntax_err(source: &str, reason: &str) -> WorkflowError {
    TopologyError::InvalidIdentifier {
        kind: "routing_expression".to_owned(),
        value: source.to_owned(),
        reason: reason.to_owned(),
    }
    .into()
}

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    source: &'a str,
}

impl<'a> Parser<'a> {
    fn peek(&self) -> Option<&Token> {
        self.tokens.get(self.pos)
    }

    fn bump(&mut self) -> Option<Token> {
        let tok = self.tokens.get(self.pos).cloned();
        if tok.is_some() {
            self.pos += 1;
        }
        tok
    }

    fn expect(&mut self, expected: &Token) -> WorkflowResult<()> {
        match self.bump() {
            Some(ref actual) if actual == expected => Ok(()),
            other => Err(expr_syntax_err(
                self.source,
                &format!("expected `{expected:?}`, found `{other:?}`"),
            )),
        }
    }

    fn check_depth(&self, depth: usize) -> WorkflowResult<()> {
        if depth > MAX_EXPR_DEPTH {
            return Err(expr_syntax_err(
                self.source,
                "expression exceeds maximum AST nesting depth",
            ));
        }
        Ok(())
    }

    fn parse_expr(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        self.check_depth(depth)?;
        let cond = self.parse_or(depth + 1)?;
        if self.peek() == Some(&Token::Question) {
            self.bump();
            let then_b = self.parse_expr(depth + 1)?;
            self.expect(&Token::Colon)?;
            let else_b = self.parse_expr(depth + 1)?;
            return Ok(ExprNode::Conditional {
                condition: Box::new(cond),
                then_branch: Box::new(then_b),
                else_branch: Box::new(else_b),
            });
        }
        Ok(cond)
    }

    fn parse_or(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        let mut left = self.parse_and(depth + 1)?;
        while self.peek() == Some(&Token::OrOr) {
            self.bump();
            let right = self.parse_and(depth + 1)?;
            left = ExprNode::Binary {
                op: BinaryOperator::Or,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_and(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        let mut left = self.parse_equality(depth + 1)?;
        while self.peek() == Some(&Token::AndAnd) {
            self.bump();
            let right = self.parse_equality(depth + 1)?;
            left = ExprNode::Binary {
                op: BinaryOperator::And,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_equality(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        let mut left = self.parse_relational(depth + 1)?;
        loop {
            let op = match self.peek() {
                Some(Token::EqEq) => BinaryOperator::Eq,
                Some(Token::NotEq) => BinaryOperator::NotEq,
                _ => break,
            };
            self.bump();
            let right = self.parse_relational(depth + 1)?;
            left = ExprNode::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_relational(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        let mut left = self.parse_additive(depth + 1)?;
        loop {
            let op = match self.peek() {
                Some(Token::Lt) => BinaryOperator::Lt,
                Some(Token::LtEq) => BinaryOperator::LtEq,
                Some(Token::Gt) => BinaryOperator::Gt,
                Some(Token::GtEq) => BinaryOperator::GtEq,
                Some(Token::In) => BinaryOperator::In,
                Some(Token::Contains) => BinaryOperator::Contains,
                Some(Token::StartsWith) => BinaryOperator::StartsWith,
                Some(Token::EndsWith) => BinaryOperator::EndsWith,
                _ => break,
            };
            self.bump();
            let right = self.parse_additive(depth + 1)?;
            left = ExprNode::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_additive(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        let mut left = self.parse_multiplicative(depth + 1)?;
        loop {
            let op = match self.peek() {
                Some(Token::Plus) => BinaryOperator::Add,
                Some(Token::Minus) => BinaryOperator::Sub,
                _ => break,
            };
            self.bump();
            let right = self.parse_multiplicative(depth + 1)?;
            left = ExprNode::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_multiplicative(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        let mut left = self.parse_unary(depth + 1)?;
        loop {
            let op = match self.peek() {
                Some(Token::Star) => BinaryOperator::Mul,
                Some(Token::Slash) => BinaryOperator::Div,
                Some(Token::Percent) => BinaryOperator::Rem,
                _ => break,
            };
            self.bump();
            let right = self.parse_unary(depth + 1)?;
            left = ExprNode::Binary {
                op,
                left: Box::new(left),
                right: Box::new(right),
            };
        }
        Ok(left)
    }

    fn parse_unary(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        self.check_depth(depth)?;
        match self.peek() {
            Some(Token::Bang) => {
                self.bump();
                let operand = self.parse_unary(depth + 1)?;
                Ok(ExprNode::Unary {
                    op: UnaryOperator::Not,
                    operand: Box::new(operand),
                })
            }
            Some(Token::Minus) => {
                self.bump();
                let operand = self.parse_unary(depth + 1)?;
                Ok(ExprNode::Unary {
                    op: UnaryOperator::Negate,
                    operand: Box::new(operand),
                })
            }
            _ => self.parse_primary(depth + 1),
        }
    }

    fn parse_primary(&mut self, depth: usize) -> WorkflowResult<ExprNode> {
        self.check_depth(depth)?;
        let Some(tok) = self.bump() else {
            return Err(expr_syntax_err(self.source, "unexpected end of expression"));
        };

        match tok {
            Token::Null => Ok(ExprNode::Literal(Value::Null)),
            Token::Bool(b) => Ok(ExprNode::Literal(Value::Bool(b))),
            Token::Int(n) => Ok(ExprNode::Literal(Value::from(n))),
            Token::Float(f) => {
                let num = serde_json::Number::from_f64(f)
                    .ok_or_else(|| expr_syntax_err(self.source, "non-finite float"))?;
                Ok(ExprNode::Literal(Value::Number(num)))
            }
            Token::Str(s) => Ok(ExprNode::Literal(Value::String(s))),
            Token::LParen => {
                let inner = self.parse_expr(depth + 1)?;
                self.expect(&Token::RParen)?;
                Ok(inner)
            }
            Token::LBracket => {
                let mut items = Vec::new();
                if self.peek() != Some(&Token::RBracket) {
                    loop {
                        items.push(self.parse_expr(depth + 1)?);
                        if self.peek() == Some(&Token::Comma) {
                            self.bump();
                        } else {
                            break;
                        }
                    }
                }
                self.expect(&Token::RBracket)?;
                Ok(ExprNode::ArrayLiteral(items))
            }
            Token::Ident(name) => {
                // Built-in function call `fn(arg1, arg2)`
                if self.peek() == Some(&Token::LParen) {
                    self.bump();
                    let mut args = Vec::new();
                    if self.peek() != Some(&Token::RParen) {
                        loop {
                            args.push(self.parse_expr(depth + 1)?);
                            if self.peek() == Some(&Token::Comma) {
                                self.bump();
                            } else {
                                break;
                            }
                        }
                    }
                    self.expect(&Token::RParen)?;
                    return Ok(ExprNode::BuiltinCall { name, args });
                }

                // Channel / state field path (`state.foo.bar[0]["baz"]` or `foo.bar`)
                let mut steps = Vec::new();
                if name != "state" {
                    steps.push(PathStep::Field(name));
                }
                loop {
                    match self.peek() {
                        Some(Token::Dot) => {
                            self.bump();
                            match self.bump() {
                                Some(Token::Ident(field)) => steps.push(PathStep::Field(field)),
                                other => {
                                    return Err(expr_syntax_err(
                                        self.source,
                                        &format!("expected field name after '.', got `{other:?}`"),
                                    ));
                                }
                            }
                        }
                        Some(Token::LBracket) => {
                            self.bump();
                            match self.bump() {
                                Some(Token::Int(idx)) if idx >= 0 => {
                                    steps.push(PathStep::Index(
                                        usize::try_from(idx).unwrap_or(0),
                                    ));
                                }
                                Some(Token::Str(key)) => steps.push(PathStep::Field(key)),
                                other => {
                                    return Err(expr_syntax_err(
                                        self.source,
                                        &format!(
                                            "expected non-negative index or string key in '[...]', got `{other:?}`"
                                        ),
                                    ));
                                }
                            }
                            self.expect(&Token::RBracket)?;
                        }
                        _ => break,
                    }
                }
                Ok(ExprNode::ChannelPath(steps))
            }
            other => Err(expr_syntax_err(
                self.source,
                &format!("unexpected token `{other:?}`"),
            )),
        }
    }
}

fn eval_node(
    node: &ExprNode,
    view: &GraphStateView,
    depth: usize,
    step_budget: &mut usize,
) -> WorkflowResult<Value> {
    if depth > MAX_EXPR_DEPTH || *step_budget == 0 {
        return Err(ExecutionError::RouterEvaluationFailed {
            source_node: "<expr_eval>".to_owned(),
            message: "expression evaluation step or recursion budget exceeded".to_owned(),
        }
        .into());
    }
    *step_budget -= 1;

    match node {
        ExprNode::Literal(v) => Ok(v.clone()),
        ExprNode::ChannelPath(steps) => Ok(resolve_path(steps, view)),
        ExprNode::ArrayLiteral(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(eval_node(item, view, depth + 1, step_budget)?);
            }
            Ok(Value::Array(out))
        }
        ExprNode::Unary { op, operand } => {
            let val = eval_node(operand, view, depth + 1, step_budget)?;
            match op {
                UnaryOperator::Not => Ok(Value::Bool(!is_truthy(&val))),
                UnaryOperator::Negate => {
                    if let Some(i) = val.as_i64() {
                        Ok(Value::from(i.saturating_neg()))
                    } else if let Some(f) = val.as_f64() {
                        Ok(serde_json::Number::from_f64(-f).map_or(Value::Null, Value::Number))
                    } else {
                        Err(eval_err("cannot negate non-numeric value"))
                    }
                }
            }
        }
        ExprNode::Conditional {
            condition,
            then_branch,
            else_branch,
        } => {
            let c = eval_node(condition, view, depth + 1, step_budget)?;
            if is_truthy(&c) {
                eval_node(then_branch, view, depth + 1, step_budget)
            } else {
                eval_node(else_branch, view, depth + 1, step_budget)
            }
        }
        ExprNode::Binary { op, left, right } => {
            // Short-circuit boolean operators!
            if *op == BinaryOperator::And {
                let l = eval_node(left, view, depth + 1, step_budget)?;
                if !is_truthy(&l) {
                    return Ok(Value::Bool(false));
                }
                let r = eval_node(right, view, depth + 1, step_budget)?;
                return Ok(Value::Bool(is_truthy(&r)));
            }
            if *op == BinaryOperator::Or {
                let l = eval_node(left, view, depth + 1, step_budget)?;
                if is_truthy(&l) {
                    return Ok(Value::Bool(true));
                }
                let r = eval_node(right, view, depth + 1, step_budget)?;
                return Ok(Value::Bool(is_truthy(&r)));
            }

            let lv = eval_node(left, view, depth + 1, step_budget)?;
            let rv = eval_node(right, view, depth + 1, step_budget)?;
            eval_binary(*op, &lv, &rv)
        }
        ExprNode::BuiltinCall { name, args } => {
            let mut evaluated = Vec::with_capacity(args.len());
            for a in args {
                evaluated.push(eval_node(a, view, depth + 1, step_budget)?);
            }
            eval_builtin(name, &evaluated)
        }
    }
}

fn resolve_path(steps: &[PathStep], view: &GraphStateView) -> Value {
    if steps.is_empty() {
        return serde_json::to_value(view.raw_channels()).unwrap_or(Value::Null);
    }
    let PathStep::Field(root_channel) = &steps[0] else {
        return Value::Null;
    };
    let Some(mut cursor) = view.get_raw(root_channel) else {
        return Value::Null;
    };

    for step in &steps[1..] {
        match (step, cursor) {
            (PathStep::Field(k), Value::Object(map)) => match map.get(k) {
                Some(next) => cursor = next,
                None => return Value::Null,
            },
            (PathStep::Index(idx), Value::Array(arr)) => match arr.get(*idx) {
                Some(next) => cursor = next,
                None => return Value::Null,
            },
            _ => return Value::Null,
        }
    }
    cursor.clone()
}

fn eval_binary(op: BinaryOperator, l: &Value, r: &Value) -> WorkflowResult<Value> {
    match op {
        BinaryOperator::Eq => Ok(Value::Bool(values_equal(l, r))),
        BinaryOperator::NotEq => Ok(Value::Bool(!values_equal(l, r))),
        BinaryOperator::Lt | BinaryOperator::LtEq | BinaryOperator::Gt | BinaryOperator::GtEq => {
            let ord = compare_values(l, r)?;
            let res = match op {
                BinaryOperator::Lt => ord.is_lt(),
                BinaryOperator::LtEq => ord.is_le(),
                BinaryOperator::Gt => ord.is_gt(),
                BinaryOperator::GtEq => ord.is_ge(),
                _ => false,
            };
            Ok(Value::Bool(res))
        }
        BinaryOperator::Add => {
            if let (Some(a), Some(b)) = (l.as_str(), r.as_str()) {
                return Ok(Value::String(format!("{a}{b}")));
            }
            numeric_arith(l, r, |a, b| a.saturating_add(b), |a, b| a + b)
        }
        BinaryOperator::Sub => numeric_arith(l, r, |a, b| a.saturating_sub(b), |a, b| a - b),
        BinaryOperator::Mul => numeric_arith(l, r, |a, b| a.saturating_mul(b), |a, b| a * b),
        BinaryOperator::Div => {
            if r.as_f64().is_some_and(|d| d == 0.0) {
                return Err(eval_err("division by zero"));
            }
            numeric_arith(l, r, |a, b| a / b, |a, b| a / b)
        }
        BinaryOperator::Rem => {
            if r.as_f64().is_some_and(|d| d == 0.0) {
                return Err(eval_err("modulo by zero"));
            }
            numeric_arith(l, r, |a, b| a % b, |a, b| a % b)
        }
        BinaryOperator::In => Ok(Value::Bool(value_contains(r, l))),
        BinaryOperator::Contains => Ok(Value::Bool(value_contains(l, r))),
        BinaryOperator::StartsWith => {
            let res = l
                .as_str()
                .zip(r.as_str())
                .is_some_and(|(s, p)| s.starts_with(p));
            Ok(Value::Bool(res))
        }
        BinaryOperator::EndsWith => {
            let res = l
                .as_str()
                .zip(r.as_str())
                .is_some_and(|(s, p)| s.ends_with(p));
            Ok(Value::Bool(res))
        }
        BinaryOperator::And | BinaryOperator::Or => unreachable!("handled via short-circuit"),
    }
}

fn values_equal(l: &Value, r: &Value) -> bool {
    if let (Some(a), Some(b)) = (l.as_f64(), r.as_f64()) {
        return (a - b).abs() < f64::EPSILON;
    }
    l == r
}

fn compare_values(l: &Value, r: &Value) -> WorkflowResult<std::cmp::Ordering> {
    if let (Some(a), Some(b)) = (l.as_i64(), r.as_i64()) {
        return Ok(a.cmp(&b));
    }
    if let (Some(a), Some(b)) = (l.as_f64(), r.as_f64()) {
        return a
            .partial_cmp(&b)
            .ok_or_else(|| eval_err("NaN numeric comparison"));
    }
    if let (Some(a), Some(b)) = (l.as_str(), r.as_str()) {
        return Ok(a.cmp(b));
    }
    Err(eval_err("incompatible types for relational comparison"))
}

fn numeric_arith<FI, FF>(l: &Value, r: &Value, int_op: FI, float_op: FF) -> WorkflowResult<Value>
where
    FI: FnOnce(i64, i64) -> i64,
    FF: FnOnce(f64, f64) -> f64,
{
    if let (Some(a), Some(b)) = (l.as_i64(), r.as_i64()) {
        return Ok(Value::from(int_op(a, b)));
    }
    if let (Some(a), Some(b)) = (l.as_f64(), r.as_f64()) {
        let res = float_op(a, b);
        return serde_json::Number::from_f64(res)
            .map(Value::Number)
            .ok_or_else(|| eval_err("arithmetic produced non-finite float"));
    }
    Err(eval_err("arithmetic requires numeric operands"))
}

fn value_contains(container: &Value, needle: &Value) -> bool {
    match container {
        Value::Array(arr) => arr.iter().any(|item| values_equal(item, needle)),
        Value::String(haystack) => needle.as_str().is_some_and(|sub| haystack.contains(sub)),
        Value::Object(map) => needle.as_str().is_some_and(|k| map.contains_key(k)),
        _ => false,
    }
}

pub fn is_truthy(val: &Value) -> bool {
    match val {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::Number(n) => n.as_f64().is_some_and(|f| f != 0.0),
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
    }
}

fn eval_builtin(name: &str, args: &[Value]) -> WorkflowResult<Value> {
    match name {
        "len" => {
            let v = args.first().unwrap_or(&Value::Null);
            let n = match v {
                Value::String(s) => s.chars().count(),
                Value::Array(a) => a.len(),
                Value::Object(o) => o.len(),
                _ => 0,
            };
            Ok(Value::from(u64::try_from(n).unwrap_or(u64::MAX)))
        }
        "is_null" => Ok(Value::Bool(args.first().is_none_or(Value::is_null))),
        "is_empty" => {
            let v = args.first().unwrap_or(&Value::Null);
            let empty = match v {
                Value::Null => true,
                Value::String(s) => s.is_empty(),
                Value::Array(a) => a.is_empty(),
                Value::Object(o) => o.is_empty(),
                _ => false,
            };
            Ok(Value::Bool(empty))
        }
        "coalesce" => {
            for a in args {
                if !a.is_null() {
                    return Ok(a.clone());
                }
            }
            Ok(Value::Null)
        }
        "lower" => Ok(Value::String(
            args.first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_lowercase(),
        )),
        "upper" => Ok(Value::String(
            args.first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_uppercase(),
        )),
        "trim" => Ok(Value::String(
            args.first()
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_owned(),
        )),
        "abs" => {
            let v = args.first().ok_or_else(|| eval_err("abs() requires 1 arg"))?;
            if let Some(i) = v.as_i64() {
                Ok(Value::from(i.saturating_abs()))
            } else if let Some(f) = v.as_f64() {
                Ok(serde_json::Number::from_f64(f.abs()).map_or(Value::Null, Value::Number))
            } else {
                Err(eval_err("abs() requires numeric argument"))
            }
        }
        "min" | "max" => {
            if args.len() != 2 {
                return Err(eval_err("min/max requires 2 arguments"));
            }
            let ord = compare_values(&args[0], &args[1])?;
            let pick_first = if name == "min" {
                ord.is_le()
            } else {
                ord.is_ge()
            };
            Ok(if pick_first {
                args[0].clone()
            } else {
                args[1].clone()
            })
        }
        "has_key" => {
            if args.len() != 2 {
                return Err(eval_err("has_key(obj, key) requires 2 arguments"));
            }
            let present = args[0]
                .as_object()
                .zip(args[1].as_str())
                .is_some_and(|(m, k)| m.contains_key(k));
            Ok(Value::Bool(present))
        }
        other => Err(eval_err(&format!("unknown built-in function `{other}`"))),
    }
}

fn eval_err(msg: &str) -> WorkflowError {
    ExecutionError::RouterEvaluationFailed {
        source_node: "<expr_eval>".to_owned(),
        message: msg.to_owned(),
    }
    .into()
}

/// Ordered boolean rule `(when_expr -> branch_key)` evaluated by `RuleTableRouter`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledRouteRule {
    pub condition: CompiledExpression,
    pub branch_key: String,
}

/// Safe declarative `ConditionalRouter` evaluating an ordered list of `CompiledRouteRule`s
/// with an optional default branch fallback (or a single string-valued `CompiledExpression`).
#[derive(Debug, Clone)]
pub struct ExpressionRouter {
    rules: Arc<Vec<CompiledRouteRule>>,
    direct_expr: Option<CompiledExpression>,
    default_branch: Option<String>,
}

impl ExpressionRouter {
    pub fn from_rules(rules: Vec<CompiledRouteRule>, default_branch: Option<String>) -> Self {
        Self {
            rules: Arc::new(rules),
            direct_expr: None,
            default_branch,
        }
    }

    pub fn from_direct_expression(
        expr: CompiledExpression,
        default_branch: Option<String>,
    ) -> Self {
        Self {
            rules: Arc::new(Vec::new()),
            direct_expr: Some(expr),
            default_branch,
        }
    }
}

impl ConditionalRouter for ExpressionRouter {
    fn select_branches<'a>(
        &'a self,
        state: &'a GraphStateView,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = WorkflowResult<RouteSelection>> + Send + 'a>,
    > {
        let res = (|| {
            if let Some(direct) = &self.direct_expr {
                let val = direct.evaluate(state)?;
                if let Some(s) = val.as_str() {
                    return Ok(RouteSelection::Single(s.to_owned()));
                }
                if let Some(arr) = val.as_array() {
                    let keys: Vec<String> = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ToOwned::to_owned)
                        .collect();
                    if !keys.is_empty() {
                        return Ok(RouteSelection::FanOut(keys));
                    }
                }
            }

            for rule in self.rules.iter() {
                if rule.condition.evaluate_bool(state)? {
                    return Ok(RouteSelection::Single(rule.branch_key.clone()));
                }
            }

            if let Some(fb) = &self.default_branch {
                return Ok(RouteSelection::Single(fb.clone()));
            }
            Err(eval_err("no routing rule matched and no default_branch configured"))
        })();
        Box::pin(async move { res })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::types::{ChannelKey, StateVersion, SuperstepIndex};
    use serde_json::json;
    use std::collections::{BTreeMap, BTreeSet};

    #[test]
    fn expression_evaluator_supports_paths_builtins_membership_and_ternary() {
        let mut map = BTreeMap::new();
        map.insert(ChannelKey::new("score").unwrap(), json!(87.5));
        map.insert(
            ChannelKey::new("tags").unwrap(),
            json!(["verified", "urgent"]),
        );
        map.insert(
            ChannelKey::new("meta").unwrap(),
            json!({"author": "  Alice  ", "attempts": 2}),
        );
        let view = GraphStateView::new(
            StateVersion(1),
            SuperstepIndex(0),
            map,
            BTreeSet::new(),
        );

        let e1 = CompiledExpression::compile(
            "score >= 85 && 'urgent' in tags && lower(trim(meta.author)) == 'alice'",
        )
        .unwrap();
        assert!(e1.evaluate_bool(&view).unwrap());

        let e2 = CompiledExpression::compile(
            "len(tags) == 2 && meta['attempts'] < 3 ? 'fast_track' : 'review'",
        )
        .unwrap();
        assert_eq!(e2.evaluate(&view).unwrap(), json!("fast_track"));
    }
}
