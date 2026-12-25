//! Recursive-Descent Parser & Parameterized SQLite Compiler for the Telemetry Query DSL.
//!
//! Parses tokenized query strings into a typed `TelemetryQuery` AST (`SELECT` projections
//! & aggregations, boolean `WHERE` predicate trees, `GROUP BY`, `ORDER BY`, `LIMIT`,
//! `OFFSET`) and compiles pushdown-capable predicates into injection-safe parameterized
//! SQLite `WHERE` clauses (`?1`, `?2`, ...) for `SqliteSpanStore`.

use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::observability::query_lexer::{QueryLexError, QueryLexer, QueryToken, QueryTokenKind};

/// Parse error encountered while constructing a `TelemetryQuery` AST.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum QueryParseError {
    #[error(transparent)]
    Lex(#[from] QueryLexError),
    #[error("query syntax error at byte {offset}: {message}")]
    Syntax { offset: usize, message: String },
}

/// Scalar literal value appearing in query predicates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum QueryLiteral {
    String(String),
    Int(i64),
    Float(f64),
    Bool(bool),
    DurationNanos(u64),
    Null,
}

impl QueryLiteral {
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(v) => Some(*v as f64),
            Self::Float(v) => Some(*v),
            Self::DurationNanos(ns) => Some(*ns as f64),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

/// Comparison operators supported on span fields and attributes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CompareOp {
    Eq,
    NotEq,
    Lt,
    LtEq,
    Gt,
    GtEq,
    Contains,
    StartsWith,
    RegexMatch,
}

/// Boolean predicate AST node over a `SpanData` record.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PredicateExpr {
    Compare {
        field: String,
        op: CompareOp,
        value: QueryLiteral,
    },
    InList {
        field: String,
        negated: bool,
        values: Vec<QueryLiteral>,
    },
    Exists {
        field: String,
    },
    HasEvent {
        event_name: String,
    },
    Not(Box<PredicateExpr>),
    And(Box<PredicateExpr>, Box<PredicateExpr>),
    Or(Box<PredicateExpr>, Box<PredicateExpr>),
}

/// Supported aggregation functions in `SELECT` clauses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AggFunc {
    Count,
    Sum,
    Avg,
    Min,
    Max,
    P95,
    P99,
}

impl AggFunc {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Count => "count",
            Self::Sum => "sum",
            Self::Avg => "avg",
            Self::Min => "min",
            Self::Max => "max",
            Self::P95 => "p95",
            Self::P99 => "p99",
        }
    }
}

/// Aggregation projection item such as `COUNT(*)`, `SUM(input_tokens)`, or `P95(duration)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AggregationSpec {
    pub func: AggFunc,
    /// `None` represents `*` (e.g. `COUNT(*)`).
    pub target_field: Option<String>,
    pub alias: String,
}

/// Sort specification in `ORDER BY`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrderBySpec {
    pub field: String,
    pub descending: bool,
}

/// Complete parsed Telemetry Query AST.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TelemetryQuery {
    pub select_fields: Vec<String>,
    pub aggregations: Vec<AggregationSpec>,
    pub filter: Option<PredicateExpr>,
    pub group_by: Vec<String>,
    pub order_by: Option<OrderBySpec>,
    pub limit: Option<usize>,
    pub offset: usize,
}

impl TelemetryQuery {
    pub fn parse(input: &str) -> Result<Self, QueryParseError> {
        let tokens = QueryLexer::tokenize(input)?;
        let mut parser = Parser { tokens, pos: 0 };
        parser.parse_query()
    }
}

struct Parser {
    tokens: Vec<QueryToken>,
    pos: usize,
}

impl Parser {
    fn peek(&self) -> &QueryToken {
        self.tokens
            .get(self.pos)
            .unwrap_or_else(|| self.tokens.last().expect("non-empty tokens"))
    }

    fn advance(&mut self) -> QueryToken {
        let tok = self.peek().clone();
        if self.pos + 1 < self.tokens.len() {
            self.pos += 1;
        }
        tok
    }

    fn syntax_err<T>(&self, msg: impl Into<String>) -> Result<T, QueryParseError> {
        Err(QueryParseError::Syntax {
            offset: self.peek().offset,
            message: msg.into(),
        })
    }

    fn parse_query(&mut self) -> Result<TelemetryQuery, QueryParseError> {
        let mut select_fields = Vec::new();
        let mut aggregations = Vec::new();

        if self.peek().kind == QueryTokenKind::Select {
            self.advance();
            loop {
                if self.peek().kind == QueryTokenKind::Star {
                    self.advance();
                } else if let Some(func) = peek_agg_func(&self.peek().kind) {
                    self.advance();
                    self.expect_kind(&QueryTokenKind::LParen, "'(' after aggregation function")?;
                    let target = if self.peek().kind == QueryTokenKind::Star {
                        self.advance();
                        None
                    } else {
                        Some(self.parse_field_name()?)
                    };
                    self.expect_kind(&QueryTokenKind::RParen, "')' closing aggregation")?;
                    let default_alias = match &target {
                        Some(f) => format!("{}_{}", func.as_str(), f.replace('.', "_")),
                        None => func.as_str().to_owned(),
                    };
                    aggregations.push(AggregationSpec {
                        func,
                        target_field: target,
                        alias: default_alias,
                    });
                } else {
                    select_fields.push(self.parse_field_name()?);
                }

                if self.peek().kind == QueryTokenKind::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        let filter = if self.peek().kind == QueryTokenKind::Where {
            self.advance();
            Some(self.parse_or_expr()?)
        } else if !matches!(
            self.peek().kind,
            QueryTokenKind::Group
                | QueryTokenKind::Order
                | QueryTokenKind::Limit
                | QueryTokenKind::Offset
                | QueryTokenKind::Eof
        ) && select_fields.is_empty()
            && aggregations.is_empty()
        {
            // Allow bare filter expression without leading `WHERE` keyword!
            Some(self.parse_or_expr()?)
        } else {
            None
        };

        let mut group_by = Vec::new();
        if self.peek().kind == QueryTokenKind::Group {
            self.advance();
            self.expect_kind(&QueryTokenKind::By, "'BY' after 'GROUP'")?;
            loop {
                group_by.push(self.parse_field_name()?);
                if self.peek().kind == QueryTokenKind::Comma {
                    self.advance();
                } else {
                    break;
                }
            }
        }

        let order_by = if self.peek().kind == QueryTokenKind::Order {
            self.advance();
            self.expect_kind(&QueryTokenKind::By, "'BY' after 'ORDER'")?;
            let field = self.parse_field_name()?;
            let descending = match self.peek().kind {
                QueryTokenKind::Desc => {
                    self.advance();
                    true
                }
                QueryTokenKind::Asc => {
                    self.advance();
                    false
                }
                _ => false,
            };
            Some(OrderBySpec { field, descending })
        } else {
            None
        };

        let limit = if self.peek().kind == QueryTokenKind::Limit {
            self.advance();
            Some(self.parse_non_neg_usize("LIMIT")?)
        } else {
            None
        };

        let offset = if self.peek().kind == QueryTokenKind::Offset {
            self.advance();
            self.parse_non_neg_usize("OFFSET")?
        } else {
            0
        };

        if self.peek().kind != QueryTokenKind::Eof {
            return self.syntax_err(format!("unexpected trailing token {:?}", self.peek().kind));
        }

        Ok(TelemetryQuery {
            select_fields,
            aggregations,
            filter,
            group_by,
            order_by,
            limit,
            offset,
        })
    }

    fn parse_or_expr(&mut self) -> Result<PredicateExpr, QueryParseError> {
        let mut left = self.parse_and_expr()?;
        while self.peek().kind == QueryTokenKind::Or {
            self.advance();
            let right = self.parse_and_expr()?;
            left = PredicateExpr::Or(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_and_expr(&mut self) -> Result<PredicateExpr, QueryParseError> {
        let mut left = self.parse_unary_expr()?;
        while self.peek().kind == QueryTokenKind::And {
            self.advance();
            let right = self.parse_unary_expr()?;
            left = PredicateExpr::And(Box::new(left), Box::new(right));
        }
        Ok(left)
    }

    fn parse_unary_expr(&mut self) -> Result<PredicateExpr, QueryParseError> {
        if self.peek().kind == QueryTokenKind::Not {
            self.advance();
            let inner = self.parse_unary_expr()?;
            return Ok(PredicateExpr::Not(Box::new(inner)));
        }
        if self.peek().kind == QueryTokenKind::LParen {
            self.advance();
            let expr = self.parse_or_expr()?;
            self.expect_kind(&QueryTokenKind::RParen, "')' closing parenthesized expression")?;
            return Ok(expr);
        }
        if self.peek().kind == QueryTokenKind::Exists {
            self.advance();
            self.expect_kind(&QueryTokenKind::LParen, "'(' after EXISTS")?;
            let field = self.parse_field_name()?;
            self.expect_kind(&QueryTokenKind::RParen, "')' after EXISTS field")?;
            return Ok(PredicateExpr::Exists { field });
        }
        if self.peek().kind == QueryTokenKind::HasEvent {
            self.advance();
            self.expect_kind(&QueryTokenKind::LParen, "'(' after HAS_EVENT")?;
            let tok = self.advance();
            let QueryTokenKind::StringLiteral(event_name) = tok.kind else {
                return Err(QueryParseError::Syntax {
                    offset: tok.offset,
                    message: "expected string literal event name in HAS_EVENT(\"...\")".to_owned(),
                });
            };
            self.expect_kind(&QueryTokenKind::RParen, "')' after HAS_EVENT")?;
            return Ok(PredicateExpr::HasEvent { event_name });
        }
        self.parse_comparison()
    }

    fn parse_comparison(&mut self) -> Result<PredicateExpr, QueryParseError> {
        let field = self.parse_field_name()?;
        if self.peek().kind == QueryTokenKind::Not {
            self.advance();
            self.expect_kind(&QueryTokenKind::In, "'IN' after 'NOT'")?;
            let values = self.parse_literal_list()?;
            return Ok(PredicateExpr::InList {
                field,
                negated: true,
                values,
            });
        }
        if self.peek().kind == QueryTokenKind::In {
            self.advance();
            let values = self.parse_literal_list()?;
            return Ok(PredicateExpr::InList {
                field,
                negated: false,
                values,
            });
        }

        let op_tok = self.advance();
        let op = match op_tok.kind {
            QueryTokenKind::Eq => CompareOp::Eq,
            QueryTokenKind::NotEq => CompareOp::NotEq,
            QueryTokenKind::Lt => CompareOp::Lt,
            QueryTokenKind::LtEq => CompareOp::LtEq,
            QueryTokenKind::Gt => CompareOp::Gt,
            QueryTokenKind::GtEq => CompareOp::GtEq,
            QueryTokenKind::Contains => CompareOp::Contains,
            QueryTokenKind::StartsWith => CompareOp::StartsWith,
            QueryTokenKind::RegexMatch => CompareOp::RegexMatch,
            other => {
                return Err(QueryParseError::Syntax {
                    offset: op_tok.offset,
                    message: format!("expected comparison operator after '{field}', got {other:?}"),
                });
            }
        };

        let value = self.parse_literal()?;
        Ok(PredicateExpr::Compare { field, op, value })
    }

    fn parse_literal_list(&mut self) -> Result<Vec<QueryLiteral>, QueryParseError> {
        self.expect_kind(&QueryTokenKind::LParen, "'(' opening IN (...) list")?;
        let mut out = Vec::new();
        loop {
            out.push(self.parse_literal()?);
            if self.peek().kind == QueryTokenKind::Comma {
                self.advance();
            } else {
                break;
            }
        }
        self.expect_kind(&QueryTokenKind::RParen, "')' closing IN (...) list")?;
        Ok(out)
    }

    fn parse_literal(&mut self) -> Result<QueryLiteral, QueryParseError> {
        let tok = self.advance();
        match tok.kind {
            QueryTokenKind::StringLiteral(s) => Ok(QueryLiteral::String(s)),
            QueryTokenKind::IntLiteral(i) => Ok(QueryLiteral::Int(i)),
            QueryTokenKind::FloatLiteral(f) => Ok(QueryLiteral::Float(f)),
            QueryTokenKind::DurationNanos(ns) => Ok(QueryLiteral::DurationNanos(ns)),
            QueryTokenKind::True => Ok(QueryLiteral::Bool(true)),
            QueryTokenKind::False => Ok(QueryLiteral::Bool(false)),
            QueryTokenKind::Null => Ok(QueryLiteral::Null),
            // Allow unquoted status enums such as `status = ERROR` or `status = OK`
            QueryTokenKind::Identifier(ident) => Ok(QueryLiteral::String(ident)),
            other => Err(QueryParseError::Syntax {
                offset: tok.offset,
                message: format!("expected literal value, got {other:?}"),
            }),
        }
    }

    fn parse_field_name(&mut self) -> Result<String, QueryParseError> {
        let tok = self.advance();
        match tok.kind {
            QueryTokenKind::Identifier(s) => Ok(s),
            other => Err(QueryParseError::Syntax {
                offset: tok.offset,
                message: format!("expected field identifier, got {other:?}"),
            }),
        }
    }

    fn parse_non_neg_usize(&mut self, clause: &str) -> Result<usize, QueryParseError> {
        let tok = self.advance();
        match tok.kind {
            QueryTokenKind::IntLiteral(v) if v >= 0 => Ok(v as usize),
            _ => Err(QueryParseError::Syntax {
                offset: tok.offset,
                message: format!("expected non-negative integer after {clause}"),
            }),
        }
    }

    fn expect_kind(&mut self, expected: &QueryTokenKind, ctx: &str) -> Result<(), QueryParseError> {
        let tok = self.advance();
        if &tok.kind == expected {
            Ok(())
        } else {
            Err(QueryParseError::Syntax {
                offset: tok.offset,
                message: format!("expected {ctx}, found {:?}", tok.kind),
            })
        }
    }
}

const fn peek_agg_func(kind: &QueryTokenKind) -> Option<AggFunc> {
    match kind {
        QueryTokenKind::AggCount => Some(AggFunc::Count),
        QueryTokenKind::AggSum => Some(AggFunc::Sum),
        QueryTokenKind::AggAvg => Some(AggFunc::Avg),
        QueryTokenKind::AggMin => Some(AggFunc::Min),
        QueryTokenKind::AggMax => Some(AggFunc::Max),
        QueryTokenKind::AggP95 => Some(AggFunc::P95),
        QueryTokenKind::AggP99 => Some(AggFunc::P99),
        _ => None,
    }
}

/// Bound parameter value for compiled SQLite `otel_spans` pushdown queries.
#[derive(Debug, Clone, PartialEq)]
pub enum SqlParamValue {
    Text(String),
    Int(i64),
    Float(f64),
}

/// Parameterized SQL pushdown fragment targeting `otel_spans` indexed columns.
#[derive(Debug, Clone, PartialEq)]
pub struct CompiledSqlFilter {
    pub where_sql: String,
    pub params: Vec<SqlParamValue>,
    /// `true` when 100% of the AST predicate was pushed into SQL; `false` when residual AST post-filtering is still required.
    pub exact_pushdown: bool,
}

/// Map canonical DSL field names to indexed columns on `otel_spans` when possible.
pub fn map_indexed_span_column(field: &str) -> Option<&'static str> {
    match field {
        "trace_id" => Some("trace_id"),
        "span_id" => Some("span_id"),
        "parent_span_id" => Some("parent_span_id"),
        "name" | "span.name" => Some("name"),
        "service.name" | "service_name" => Some("service_name"),
        "duration" | "duration_ns" => Some("duration_ns"),
        "start_time_ns" => Some("start_time_ns"),
        "end_time_ns" => Some("end_time_ns"),
        "gen_ai.system" | "system" => Some("gen_ai_system"),
        "gen_ai.operation.name" | "operation" => Some("gen_ai_operation"),
        "gen_ai.request.model" | "gen_ai.response.model" | "model" => Some("gen_ai_model"),
        "gen_ai.tool.name" | "tool.name" | "tool_name" => Some("tool_name"),
        "gen_ai.agent.name" | "agent.name" | "agent_name" => Some("agent_name"),
        "gen_ai.conversation.id" | "conversation_id" => Some("conversation_id"),
        "gen_ai.usage.input_tokens" | "input_tokens" => Some("input_tokens"),
        "gen_ai.usage.output_tokens" | "output_tokens" => Some("output_tokens"),
        "gen_ai.usage.reasoning_tokens" | "reasoning_tokens" => Some("reasoning_tokens"),
        _ => None,
    }
}

/// Compile pushdown-eligible subtrees of `PredicateExpr` into parameterized SQLite `WHERE` SQL.
pub fn compile_sqlite_pushdown(filter: Option<&PredicateExpr>) -> CompiledSqlFilter {
    let Some(expr) = filter else {
        return CompiledSqlFilter {
            where_sql: "1 = 1".to_owned(),
            params: Vec::new(),
            exact_pushdown: true,
        };
    };
    let mut params = Vec::new();
    let mut exact = true;
    let sql = compile_expr_node(expr, &mut params, &mut exact);
    CompiledSqlFilter {
        where_sql: sql,
        params,
        exact_pushdown: exact,
    }
}

fn compile_expr_node(
    expr: &PredicateExpr,
    params: &mut Vec<SqlParamValue>,
    exact: &mut bool,
) -> String {
    match expr {
        PredicateExpr::And(a, b) => {
            let lhs = compile_expr_node(a, params, exact);
            let rhs = compile_expr_node(b, params, exact);
            format!("({lhs} AND {rhs})")
        }
        PredicateExpr::Or(a, b) => {
            let mut sub_params = Vec::new();
            let mut sub_exact = true;
            let _ = compile_expr_node(a, &mut sub_params, &mut sub_exact);
            let _ = compile_expr_node(b, &mut sub_params, &mut sub_exact);
            if sub_exact {
                // Re-compile directly onto `params` so `?N` indices stay contiguous!
                let real_lhs = compile_expr_node(a, params, exact);
                let real_rhs = compile_expr_node(b, params, exact);
                format!("({real_lhs} OR {real_rhs})")
            } else {
                *exact = false;
                "1 = 1".to_owned()
            }
        }
        PredicateExpr::Compare { field, op, value } => {
            if (field == "status" || field == "otel.status_code")
                && matches!(op, CompareOp::Eq | CompareOp::NotEq)
                && let Some(s) = value.as_str()
            {
                let code = match s.to_ascii_uppercase().as_str() {
                    "ERROR" => 2i64,
                    "OK" => 1i64,
                    "UNSET" => 0i64,
                    _ => {
                        *exact = false;
                        return "1 = 1".to_owned();
                    }
                };
                params.push(SqlParamValue::Int(code));
                let sym = if *op == CompareOp::Eq { "=" } else { "!=" };
                return format!("status_code {sym} ?{}", params.len());
            }

            let Some(col) = map_indexed_span_column(field) else {
                *exact = false;
                return "1 = 1".to_owned();
            };

            let sql_op = match op {
                CompareOp::Eq => "=",
                CompareOp::NotEq => "!=",
                CompareOp::Lt => "<",
                CompareOp::LtEq => "<=",
                CompareOp::Gt => ">",
                CompareOp::GtEq => ">=",
                CompareOp::Contains => {
                    if let Some(s) = value.as_str() {
                        params.push(SqlParamValue::Text(format!("%{s}%")));
                        return format!("{col} LIKE ?{}", params.len());
                    }
                    *exact = false;
                    return "1 = 1".to_owned();
                }
                CompareOp::StartsWith => {
                    if let Some(s) = value.as_str() {
                        params.push(SqlParamValue::Text(format!("{s}%")));
                        return format!("{col} LIKE ?{}", params.len());
                    }
                    *exact = false;
                    return "1 = 1".to_owned();
                }
                CompareOp::RegexMatch => {
                    *exact = false;
                    return "1 = 1".to_owned();
                }
            };

            match push_sql_literal(value, params) {
                Some(idx) => format!("{col} {sql_op} ?{idx}"),
                None => {
                    *exact = false;
                    "1 = 1".to_owned()
                }
            }
        }
        PredicateExpr::InList {
            field,
            negated,
            values,
        } => {
            let Some(col) = map_indexed_span_column(field) else {
                *exact = false;
                return "1 = 1".to_owned();
            };
            let mut placeholders = Vec::with_capacity(values.len());
            for v in values {
                let Some(idx) = push_sql_literal(v, params) else {
                    *exact = false;
                    return "1 = 1".to_owned();
                };
                placeholders.push(format!("?{idx}"));
            }
            let kw = if *negated { "NOT IN" } else { "IN" };
            format!("{col} {kw} ({})", placeholders.join(", "))
        }
        _ => {
            *exact = false;
            "1 = 1".to_owned()
        }
    }
}

fn push_sql_literal(lit: &QueryLiteral, params: &mut Vec<SqlParamValue>) -> Option<usize> {
    match lit {
        QueryLiteral::String(s) => params.push(SqlParamValue::Text(s.clone())),
        QueryLiteral::Int(i) => params.push(SqlParamValue::Int(*i)),
        QueryLiteral::Float(f) => params.push(SqlParamValue::Float(*f)),
        QueryLiteral::DurationNanos(ns) => {
            params.push(SqlParamValue::Int(i64::try_from(*ns).unwrap_or(i64::MAX)))
        }
        QueryLiteral::Bool(_) | QueryLiteral::Null => return None,
    }
    Some(params.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parser_builds_ast_and_compiles_parameterized_sqlite_pushdown() {
        let q = TelemetryQuery::parse(
            r#"SELECT COUNT(*), SUM(input_tokens), P95(duration)
               WHERE gen_ai.request.model IN ("claude-sonnet-4", "gpt-4.1")
                 AND duration >= 150ms AND status = ERROR
               GROUP BY gen_ai.request.model
               ORDER BY sum_input_tokens DESC LIMIT 10"#,
        )
        .expect("parsed query");

        assert_eq!(q.aggregations.len(), 3);
        assert_eq!(q.group_by, vec!["gen_ai.request.model"]);
        assert_eq!(q.limit, Some(10));

        let compiled = compile_sqlite_pushdown(q.filter.as_ref());
        assert!(compiled.exact_pushdown);
        assert_eq!(compiled.params.len(), 4);
        assert!(compiled.where_sql.contains("gen_ai_model IN (?1, ?2)"));
    }
}
