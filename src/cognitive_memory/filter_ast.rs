//! Metadata & Temporal Filter Abstract Syntax Tree (AST), Recursive-Descent Query DSL Parser,
//! Algebraic AST Optimizer, and Document Record Predicate Evaluator for Hybrid Memory Retrieval.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use super::types::{CognitiveMemoryError, SessionId, TimeWindow};

/// Primitive scalar value supported in metadata filter expressions.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "val", rename_all = "snake_case")]
pub enum FilterValue {
    Text(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl FilterValue {
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            _ => None,
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }
}

/// Canonical metadata envelope attached to every indexed hybrid memory document.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HybridDocMetadata {
    pub doc_id: String,
    pub source_kind: String,
    pub session_id: Option<SessionId>,
    pub timestamp_ms: i64,
    pub valid_until_ms: Option<i64>,
    pub importance: f64,
    pub tags: BTreeSet<String>,
    pub entity_ids: BTreeSet<String>,
    pub attributes: BTreeMap<String, FilterValue>,
}

impl HybridDocMetadata {
    pub fn new(doc_id: impl Into<String>, source_kind: impl Into<String>, timestamp_ms: i64) -> Self {
        Self {
            doc_id: doc_id.into(),
            source_kind: source_kind.into(),
            session_id: None,
            timestamp_ms,
            valid_until_ms: None,
            importance: 0.5,
            tags: BTreeSet::new(),
            entity_ids: BTreeSet::new(),
            attributes: BTreeMap::new(),
        }
    }

    pub fn with_session(mut self, session_id: SessionId) -> Self {
        self.session_id = Some(session_id);
        self
    }

    pub fn with_importance(mut self, importance: f64) -> Self {
        self.importance = importance.clamp(0.0, 1.0);
        self
    }

    pub fn with_tags(mut self, tags: impl IntoIterator<Item = String>) -> Self {
        self.tags = tags.into_iter().map(|t| t.trim().to_lowercase()).collect();
        self
    }

    pub fn with_entities(mut self, entities: impl IntoIterator<Item = String>) -> Self {
        self.entity_ids = entities.into_iter().collect();
        self
    }

    pub fn with_attr(mut self, key: impl Into<String>, val: FilterValue) -> Self {
        self.attributes.insert(key.into(), val);
        self
    }

    /// Resolves built-in virtual fields (`doc_id`, `source_kind`, `session_id`, `timestamp_ms`,
    /// `importance`) as well as user-defined `attributes`.
    pub fn lookup_field(&self, field: &str) -> Option<FilterValue> {
        match field {
            "doc_id" | "id" => Some(FilterValue::Text(self.doc_id.clone())),
            "source_kind" | "kind" => Some(FilterValue::Text(self.source_kind.clone())),
            "session_id" | "session" => self
                .session_id
                .as_ref()
                .map(|s| FilterValue::Text(s.as_str().to_owned())),
            "timestamp_ms" | "timestamp" => Some(FilterValue::Int(self.timestamp_ms)),
            "valid_until_ms" => self.valid_until_ms.map(FilterValue::Int),
            "importance" | "salience" => Some(FilterValue::Float(self.importance)),
            other => self.attributes.get(other).cloned(),
        }
    }
}

/// Composable boolean & relational Filter AST evaluated during hybrid lexical/vector retrieval.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum FilterExpr {
    AlwaysTrue,
    AlwaysFalse,
    All { children: Vec<FilterExpr> },
    Any { children: Vec<FilterExpr> },
    Not { child: Box<FilterExpr> },
    Eq { field: String, value: FilterValue },
    Ne { field: String, value: FilterValue },
    Gt { field: String, value: FilterValue },
    Gte { field: String, value: FilterValue },
    Lt { field: String, value: FilterValue },
    Lte { field: String, value: FilterValue },
    In { field: String, values: Vec<FilterValue> },
    Prefix { field: String, prefix: String },
    Contains { field: String, substring: String },
    HasTag { tag: String },
    HasAllTags { tags: Vec<String> },
    HasEntity { entity_id: String },
    TemporalWindow { window: TimeWindow },
    Exists { field: String },
}

impl FilterExpr {
    pub fn and(a: FilterExpr, b: FilterExpr) -> Self {
        Self::All {
            children: vec![a, b],
        }
    }

    pub fn or(a: FilterExpr, b: FilterExpr) -> Self {
        Self::Any {
            children: vec![a, b],
        }
    }

    pub fn negate(child: FilterExpr) -> Self {
        Self::Not {
            child: Box::new(child),
        }
    }

    /// Evaluates whether `meta` satisfies this filter expression.
    pub fn matches(&self, meta: &HybridDocMetadata) -> bool {
        match self {
            Self::AlwaysTrue => true,
            Self::AlwaysFalse => false,
            Self::All { children } => children.iter().all(|c| c.matches(meta)),
            Self::Any { children } => children.iter().any(|c| c.matches(meta)),
            Self::Not { child } => !child.matches(meta),
            Self::Eq { field, value } => meta
                .lookup_field(field)
                .is_some_and(|actual| values_equal(&actual, value)),
            Self::Ne { field, value } => meta
                .lookup_field(field)
                .is_none_or(|actual| !values_equal(&actual, value)),
            Self::Gt { field, value } => meta
                .lookup_field(field)
                .and_then(|actual| compare_values(&actual, value))
                .is_some_and(|ord| ord.is_gt()),
            Self::Gte { field, value } => meta
                .lookup_field(field)
                .and_then(|actual| compare_values(&actual, value))
                .is_some_and(|ord| ord.is_ge()),
            Self::Lt { field, value } => meta
                .lookup_field(field)
                .and_then(|actual| compare_values(&actual, value))
                .is_some_and(|ord| ord.is_lt()),
            Self::Lte { field, value } => meta
                .lookup_field(field)
                .and_then(|actual| compare_values(&actual, value))
                .is_some_and(|ord| ord.is_le()),
            Self::In { field, values } => meta
                .lookup_field(field)
                .is_some_and(|actual| values.iter().any(|v| values_equal(&actual, v))),
            Self::Prefix { field, prefix } => meta
                .lookup_field(field)
                .and_then(|v| v.as_str().map(|s| s.starts_with(prefix.as_str())))
                .unwrap_or(false),
            Self::Contains { field, substring } => meta
                .lookup_field(field)
                .and_then(|v| {
                    v.as_str()
                        .map(|s| s.to_lowercase().contains(&substring.to_lowercase()))
                })
                .unwrap_or(false),
            Self::HasTag { tag } => meta.tags.contains(&tag.trim().to_lowercase()),
            Self::HasAllTags { tags } => tags
                .iter()
                .all(|t| meta.tags.contains(&t.trim().to_lowercase())),
            Self::HasEntity { entity_id } => meta.entity_ids.contains(entity_id),
            Self::TemporalWindow { window } => window.contains(meta.timestamp_ms),
            Self::Exists { field } => meta.lookup_field(field).is_some(),
        }
    }

    /// Algebraically simplifies the AST via double-negation elimination, constant folding,
    /// associative flattening of `All`/`Any`, and heuristic selectivity ordering.
    pub fn optimize(self) -> Self {
        match self {
            Self::Not { child } => match child.optimize() {
                Self::AlwaysTrue => Self::AlwaysFalse,
                Self::AlwaysFalse => Self::AlwaysTrue,
                Self::Not { child: inner } => *inner,
                Self::Eq { field, value } => Self::Ne { field, value },
                Self::Ne { field, value } => Self::Eq { field, value },
                other => Self::Not {
                    child: Box::new(other),
                },
            },
            Self::All { children } => {
                let mut flat = Vec::new();
                for c in children {
                    match c.optimize() {
                        Self::AlwaysTrue => {}
                        Self::AlwaysFalse => return Self::AlwaysFalse,
                        Self::All { children: nested } => flat.extend(nested),
                        other => flat.push(other),
                    }
                }
                if flat.is_empty() {
                    Self::AlwaysTrue
                } else if flat.len() == 1 {
                    flat.into_iter().next().unwrap()
                } else {
                    flat.sort_by_key(estimated_eval_cost);
                    Self::All { children: flat }
                }
            }
            Self::Any { children } => {
                let mut flat = Vec::new();
                for c in children {
                    match c.optimize() {
                        Self::AlwaysFalse => {}
                        Self::AlwaysTrue => return Self::AlwaysTrue,
                        Self::Any { children: nested } => flat.extend(nested),
                        other => flat.push(other),
                    }
                }
                if flat.is_empty() {
                    Self::AlwaysFalse
                } else if flat.len() == 1 {
                    flat.into_iter().next().unwrap()
                } else {
                    flat.sort_by_key(estimated_eval_cost);
                    Self::Any { children: flat }
                }
            }
            Self::In { field, values } if values.is_empty() => {
                let _ = field;
                Self::AlwaysFalse
            }
            Self::HasAllTags { tags } if tags.is_empty() => Self::AlwaysTrue,
            leaf => leaf,
        }
    }

    /// Parses a human/LLM-friendly filter DSL string into an optimized `FilterExpr`.
    ///
    /// Grammar examples:
    /// - `session == "sess_1" AND importance >= 0.6 AND HAS_TAG("rust")`
    /// - `(kind == 'fact' OR kind == 'recall') AND NOT HAS_TAG('ephemeral')`
    /// - `role IN ('user', 'assistant') AND EXISTS(session_id)`
    pub fn parse_dsl(input: &str) -> Result<Self, CognitiveMemoryError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Ok(Self::AlwaysTrue);
        }
        let tokens = tokenize_dsl(trimmed)?;
        let mut parser = DslParser { tokens, pos: 0 };
        let expr = parser.parse_or()?;
        if parser.pos < parser.tokens.len() {
            return Err(CognitiveMemoryError::Validation(format!(
                "unexpected trailing token in filter DSL at token index {}",
                parser.pos
            )));
        }
        Ok(expr.optimize())
    }
}

fn estimated_eval_cost(expr: &FilterExpr) -> u8 {
    match expr {
        FilterExpr::AlwaysTrue | FilterExpr::AlwaysFalse => 0,
        FilterExpr::TemporalWindow { .. } | FilterExpr::Exists { .. } => 1,
        FilterExpr::HasTag { .. } | FilterExpr::HasEntity { .. } => 2,
        FilterExpr::Eq { .. } | FilterExpr::Ne { .. } | FilterExpr::Gt { .. }
        | FilterExpr::Gte { .. } | FilterExpr::Lt { .. } | FilterExpr::Lte { .. } => 3,
        FilterExpr::Prefix { .. } | FilterExpr::HasAllTags { .. } => 4,
        FilterExpr::In { .. } | FilterExpr::Contains { .. } => 5,
        FilterExpr::Not { .. } => 6,
        FilterExpr::All { .. } | FilterExpr::Any { .. } => 8,
    }
}

fn values_equal(a: &FilterValue, b: &FilterValue) -> bool {
    match (a, b) {
        (FilterValue::Text(x), FilterValue::Text(y)) => x == y,
        (FilterValue::Bool(x), FilterValue::Bool(y)) => x == y,
        (FilterValue::Int(x), FilterValue::Int(y)) => x == y,
        _ => {
            if let (Some(fa), Some(fb)) = (a.as_f64(), b.as_f64()) {
                (fa - fb).abs() <= 1e-9
            } else {
                false
            }
        }
    }
}

fn compare_values(a: &FilterValue, b: &FilterValue) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (FilterValue::Int(x), FilterValue::Int(y)) => Some(x.cmp(y)),
        (FilterValue::Text(x), FilterValue::Text(y)) => Some(x.cmp(y)),
        _ => {
            let fa = a.as_f64()?;
            let fb = b.as_f64()?;
            fa.partial_cmp(&fb)
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
enum DslToken {
    LParen,
    RParen,
    Comma,
    And,
    Or,
    Not,
    Eq,
    Ne,
    Gt,
    Gte,
    Lt,
    Lte,
    In,
    Prefix,
    Contains,
    HasTag,
    HasEntity,
    Exists,
    Ident(String),
    StrLit(String),
    IntLit(i64),
    FloatLit(f64),
    BoolLit(bool),
}

fn tokenize_dsl(input: &str) -> Result<Vec<DslToken>, CognitiveMemoryError> {
    let chars: Vec<char> = input.chars().collect();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < chars.len() {
        let ch = chars[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '(' => {
                out.push(DslToken::LParen);
                i += 1;
            }
            ')' => {
                out.push(DslToken::RParen);
                i += 1;
            }
            ',' => {
                out.push(DslToken::Comma);
                i += 1;
            }
            '&' if i + 1 < chars.len() && chars[i + 1] == '&' => {
                out.push(DslToken::And);
                i += 2;
            }
            '|' if i + 1 < chars.len() && chars[i + 1] == '|' => {
                out.push(DslToken::Or);
                i += 2;
            }
            '=' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                out.push(DslToken::Eq);
                i += 2;
            }
            '=' => {
                out.push(DslToken::Eq);
                i += 1;
            }
            '!' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                out.push(DslToken::Ne);
                i += 2;
            }
            '!' => {
                out.push(DslToken::Not);
                i += 1;
            }
            '>' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                out.push(DslToken::Gte);
                i += 2;
            }
            '>' => {
                out.push(DslToken::Gt);
                i += 1;
            }
            '<' if i + 1 < chars.len() && chars[i + 1] == '=' => {
                out.push(DslToken::Lte);
                i += 2;
            }
            '<' => {
                out.push(DslToken::Lt);
                i += 1;
            }
            '\'' | '"' => {
                let quote = ch;
                i += 1;
                let mut s = String::new();
                let mut closed = false;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        s.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    if chars[i] == quote {
                        closed = true;
                        i += 1;
                        break;
                    }
                    s.push(chars[i]);
                    i += 1;
                }
                if !closed {
                    return Err(CognitiveMemoryError::Validation(
                        "unterminated string literal in filter DSL".to_owned(),
                    ));
                }
                out.push(DslToken::StrLit(s));
            }
            c if c.is_ascii_digit() || (c == '-' && i + 1 < chars.len() && chars[i + 1].is_ascii_digit()) => {
                let start = i;
                i += 1;
                let mut has_dot = false;
                while i < chars.len() && (chars[i].is_ascii_digit() || (chars[i] == '.' && !has_dot)) {
                    if chars[i] == '.' {
                        has_dot = true;
                    }
                    i += 1;
                }
                let raw_num: String = chars[start..i].iter().collect();
                if has_dot {
                    let f: f64 = raw_num.parse().map_err(|e| {
                        CognitiveMemoryError::Validation(format!("invalid float '{raw_num}': {e}"))
                    })?;
                    out.push(DslToken::FloatLit(f));
                } else {
                    let n: i64 = raw_num.parse().map_err(|e| {
                        CognitiveMemoryError::Validation(format!("invalid integer '{raw_num}': {e}"))
                    })?;
                    out.push(DslToken::IntLit(n));
                }
            }
            c if c.is_alphabetic() || c == '_' => {
                let start = i;
                while i < chars.len()
                    && (chars[i].is_alphanumeric() || chars[i] == '_' || chars[i] == '.' || chars[i] == '-')
                {
                    i += 1;
                }
                let word: String = chars[start..i].iter().collect();
                match word.to_ascii_uppercase().as_str() {
                    "AND" => out.push(DslToken::And),
                    "OR" => out.push(DslToken::Or),
                    "NOT" => out.push(DslToken::Not),
                    "IN" => out.push(DslToken::In),
                    "PREFIX" => out.push(DslToken::Prefix),
                    "CONTAINS" => out.push(DslToken::Contains),
                    "HAS_TAG" => out.push(DslToken::HasTag),
                    "HAS_ENTITY" => out.push(DslToken::HasEntity),
                    "EXISTS" => out.push(DslToken::Exists),
                    "TRUE" => out.push(DslToken::BoolLit(true)),
                    "FALSE" => out.push(DslToken::BoolLit(false)),
                    _ => out.push(DslToken::Ident(word)),
                }
            }
            other => {
                return Err(CognitiveMemoryError::Validation(format!(
                    "unexpected character '{other}' in filter DSL"
                )));
            }
        }
    }
    Ok(out)
}

struct DslParser {
    tokens: Vec<DslToken>,
    pos: usize,
}

impl DslParser {
    fn peek(&self) -> Option<&DslToken> {
        self.tokens.get(self.pos)
    }

    fn next_tok(&mut self) -> Option<DslToken> {
        let tok = self.tokens.get(self.pos).cloned()?;
        self.pos += 1;
        Some(tok)
    }

    fn expect(&mut self, expected: &DslToken) -> Result<(), CognitiveMemoryError> {
        match self.next_tok() {
            Some(ref actual) if actual == expected => Ok(()),
            other => Err(CognitiveMemoryError::Validation(format!(
                "expected {:?}, got {:?} in filter DSL",
                expected, other
            ))),
        }
    }

    fn parse_or(&mut self) -> Result<FilterExpr, CognitiveMemoryError> {
        let mut left = self.parse_and()?;
        while matches!(self.peek(), Some(DslToken::Or)) {
            self.pos += 1;
            let right = self.parse_and()?;
            left = FilterExpr::or(left, right);
        }
        Ok(left)
    }

    fn parse_and(&mut self) -> Result<FilterExpr, CognitiveMemoryError> {
        let mut left = self.parse_unary()?;
        while matches!(self.peek(), Some(DslToken::And)) {
            self.pos += 1;
            let right = self.parse_unary()?;
            left = FilterExpr::and(left, right);
        }
        Ok(left)
    }

    fn parse_unary(&mut self) -> Result<FilterExpr, CognitiveMemoryError> {
        if matches!(self.peek(), Some(DslToken::Not)) {
            self.pos += 1;
            let inner = self.parse_unary()?;
            return Ok(FilterExpr::negate(inner));
        }
        self.parse_primary()
    }

    fn parse_primary(&mut self) -> Result<FilterExpr, CognitiveMemoryError> {
        match self.next_tok() {
            Some(DslToken::LParen) => {
                let expr = self.parse_or()?;
                self.expect(&DslToken::RParen)?;
                Ok(expr)
            }
            Some(DslToken::BoolLit(true)) => Ok(FilterExpr::AlwaysTrue),
            Some(DslToken::BoolLit(false)) => Ok(FilterExpr::AlwaysFalse),
            Some(DslToken::HasTag) => {
                self.expect(&DslToken::LParen)?;
                let tag = self.parse_string_arg()?;
                self.expect(&DslToken::RParen)?;
                Ok(FilterExpr::HasTag { tag })
            }
            Some(DslToken::HasEntity) => {
                self.expect(&DslToken::LParen)?;
                let entity_id = self.parse_string_arg()?;
                self.expect(&DslToken::RParen)?;
                Ok(FilterExpr::HasEntity { entity_id })
            }
            Some(DslToken::Exists) => {
                self.expect(&DslToken::LParen)?;
                let field = self.parse_field_name()?;
                self.expect(&DslToken::RParen)?;
                Ok(FilterExpr::Exists { field })
            }
            Some(DslToken::Ident(field)) => self.parse_comparison(field),
            other => Err(CognitiveMemoryError::Validation(format!(
                "unexpected token {:?} in filter DSL expression",
                other
            ))),
        }
    }

    fn parse_comparison(&mut self, field: String) -> Result<FilterExpr, CognitiveMemoryError> {
        match self.next_tok() {
            Some(DslToken::Eq) => Ok(FilterExpr::Eq {
                field,
                value: self.parse_value()?,
            }),
            Some(DslToken::Ne) => Ok(FilterExpr::Ne {
                field,
                value: self.parse_value()?,
            }),
            Some(DslToken::Gt) => Ok(FilterExpr::Gt {
                field,
                value: self.parse_value()?,
            }),
            Some(DslToken::Gte) => Ok(FilterExpr::Gte {
                field,
                value: self.parse_value()?,
            }),
            Some(DslToken::Lt) => Ok(FilterExpr::Lt {
                field,
                value: self.parse_value()?,
            }),
            Some(DslToken::Lte) => Ok(FilterExpr::Lte {
                field,
                value: self.parse_value()?,
            }),
            Some(DslToken::Prefix) => Ok(FilterExpr::Prefix {
                field,
                prefix: self.parse_string_arg()?,
            }),
            Some(DslToken::Contains) => Ok(FilterExpr::Contains {
                field,
                substring: self.parse_string_arg()?,
            }),
            Some(DslToken::In) => {
                self.expect(&DslToken::LParen)?;
                let mut values = Vec::new();
                if !matches!(self.peek(), Some(DslToken::RParen)) {
                    values.push(self.parse_value()?);
                    while matches!(self.peek(), Some(DslToken::Comma)) {
                        self.pos += 1;
                        values.push(self.parse_value()?);
                    }
                }
                self.expect(&DslToken::RParen)?;
                Ok(FilterExpr::In { field, values })
            }
            other => Err(CognitiveMemoryError::Validation(format!(
                "expected comparison operator after field '{field}', got {:?}",
                other
            ))),
        }
    }

    fn parse_value(&mut self) -> Result<FilterValue, CognitiveMemoryError> {
        match self.next_tok() {
            Some(DslToken::StrLit(s)) | Some(DslToken::Ident(s)) => Ok(FilterValue::Text(s)),
            Some(DslToken::IntLit(i)) => Ok(FilterValue::Int(i)),
            Some(DslToken::FloatLit(f)) => Ok(FilterValue::Float(f)),
            Some(DslToken::BoolLit(b)) => Ok(FilterValue::Bool(b)),
            other => Err(CognitiveMemoryError::Validation(format!(
                "expected scalar value literal, got {:?}",
                other
            ))),
        }
    }

    fn parse_string_arg(&mut self) -> Result<String, CognitiveMemoryError> {
        match self.next_tok() {
            Some(DslToken::StrLit(s)) | Some(DslToken::Ident(s)) => Ok(s),
            other => Err(CognitiveMemoryError::Validation(format!(
                "expected string or identifier argument, got {:?}",
                other
            ))),
        }
    }

    fn parse_field_name(&mut self) -> Result<String, CognitiveMemoryError> {
        self.parse_string_arg()
    }
}
