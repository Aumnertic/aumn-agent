//! Sandboxed Runtime `CodeActValue` with Deep Heap-Byte Accounting, JSON
//! Conversion, Structural Equality, and Context-Safe Compaction.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::Arc;

use serde_json::{Map, Number, Value};

use crate::mcp_hub::codeact::ast::Stmt;

/// Captured lexical closure created by `|x, y| expr` lambda literals.
#[derive(Debug, Clone, PartialEq)]
pub struct LambdaClosure {
    pub params: Vec<String>,
    pub body: Vec<Stmt>,
    pub captured: BTreeMap<String, CodeActValue>,
}

/// Immutable-by-sharing runtime value inside the CodeAct interpreter.
#[derive(Debug, Clone)]
pub enum CodeActValue {
    Null,
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(Arc<str>),
    List(Arc<Vec<CodeActValue>>),
    Map(Arc<BTreeMap<String, CodeActValue>>),
    Lambda(Arc<LambdaClosure>),
}

impl PartialEq for CodeActValue {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Null, Self::Null) => true,
            (Self::Bool(a), Self::Bool(b)) => a == b,
            (Self::Int(a), Self::Int(b)) => a == b,
            (Self::Int(a), Self::Float(b)) => (*a as f64) == *b,
            (Self::Float(a), Self::Int(b)) => *a == (*b as f64),
            (Self::Float(a), Self::Float(b)) => a == b,
            (Self::Str(a), Self::Str(b)) => a == b,
            (Self::List(a), Self::List(b)) => a == b,
            (Self::Map(a), Self::Map(b)) => a == b,
            _ => false,
        }
    }
}

impl CodeActValue {
    pub fn string(s: impl Into<String>) -> Self {
        Self::Str(Arc::from(s.into()))
    }

    pub fn list(items: Vec<CodeActValue>) -> Self {
        Self::List(Arc::new(items))
    }

    pub fn map(entries: BTreeMap<String, CodeActValue>) -> Self {
        Self::Map(Arc::new(entries))
    }

    pub fn type_name(&self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Bool(_) => "bool",
            Self::Int(_) => "int",
            Self::Float(_) => "float",
            Self::Str(_) => "string",
            Self::List(_) => "list",
            Self::Map(_) => "map",
            Self::Lambda(_) => "lambda",
        }
    }

    pub fn is_truthy(&self) -> bool {
        match self {
            Self::Null => false,
            Self::Bool(b) => *b,
            Self::Int(n) => *n != 0,
            Self::Float(f) => *f != 0.0 && !f.is_nan(),
            Self::Str(s) => !s.is_empty(),
            Self::List(xs) => !xs.is_empty(),
            Self::Map(m) => !m.is_empty(),
            Self::Lambda(_) => true,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(i) => Some(*i as f64),
            Self::Float(f) => Some(*f),
            _ => None,
        }
    }

    /// Estimates logical memory footprint (ignoring `Arc` deduplication so
    /// exponential `let x = [x, x]` amplification attacks are still caught!).
    pub fn logical_byte_size(&self) -> usize {
        self.logical_byte_size_bounded(24)
    }

    fn logical_byte_size_bounded(&self, max_depth: usize) -> usize {
        if max_depth == 0 {
            return 32;
        }
        match self {
            Self::Null | Self::Bool(_) => 8,
            Self::Int(_) | Self::Float(_) => 16,
            Self::Str(s) => 24 + s.len(),
            Self::List(xs) => {
                32 + xs
                    .iter()
                    .fold(0usize, |acc, v| acc.saturating_add(v.logical_byte_size_bounded(max_depth - 1)))
            }
            Self::Map(m) => {
                48 + m.iter().fold(0usize, |acc, (k, v)| {
                    acc.saturating_add(24 + k.len())
                        .saturating_add(v.logical_byte_size_bounded(max_depth - 1))
                })
            }
            Self::Lambda(c) => 64 + c.captured.len() * 32,
        }
    }

    pub fn from_json(val: &Value) -> Self {
        match val {
            Value::Null => Self::Null,
            Value::Bool(b) => Self::Bool(*b),
            Value::Number(n) => {
                if let Some(i) = n.as_i64() {
                    Self::Int(i)
                } else if let Some(u) = n.as_u64() {
                    if let Ok(i) = i64::try_from(u) {
                        Self::Int(i)
                    } else {
                        Self::Float(u as f64)
                    }
                } else {
                    Self::Float(n.as_f64().unwrap_or(0.0))
                }
            }
            Value::String(s) => Self::string(s.clone()),
            Value::Array(arr) => Self::list(arr.iter().map(Self::from_json).collect()),
            Value::Object(obj) => {
                let mut map = BTreeMap::new();
                for (k, v) in obj {
                    map.insert(k.clone(), Self::from_json(v));
                }
                Self::map(map)
            }
        }
    }

    pub fn to_json(&self) -> Value {
        match self {
            Self::Null => Value::Null,
            Self::Bool(b) => Value::Bool(*b),
            Self::Int(i) => Value::Number(Number::from(*i)),
            Self::Float(f) => Number::from_f64(*f)
                .map(Value::Number)
                .unwrap_or(Value::Null),
            Self::Str(s) => Value::String(s.to_string()),
            Self::List(xs) => Value::Array(xs.iter().map(Self::to_json).collect()),
            Self::Map(m) => {
                let mut obj = Map::with_capacity(m.len());
                for (k, v) in m.iter() {
                    obj.insert(k.clone(), v.to_json());
                }
                Value::Object(obj)
            }
            Self::Lambda(c) => Value::String(format!("<lambda/{}>", c.params.len())),
        }
    }

    /// Compacts oversized final return values so a careless script returning an
    /// unfiltered 5-MB blob never blows up the LLM's context window.
    pub fn compact_to_byte_budget(&self, max_bytes: usize) -> (Value, bool) {
        let full = self.to_json();
        let serialized = serde_json::to_string(&full).unwrap_or_default();
        if serialized.len() <= max_bytes {
            return (full, false);
        }
        match self {
            Self::Str(s) => {
                let keep_chars = (max_bytes.saturating_sub(64)).max(16) / 2;
                let preview = utf8_char_prefix(s, keep_chars);
                (
                    serde_json::json!({
                        "_truncated": true,
                        "total_bytes": s.len(),
                        "preview": preview,
                    }),
                    true,
                )
            }
            Self::List(items) => {
                let mut kept = Vec::new();
                let mut acc_bytes = 64usize;
                for item in items.iter() {
                    let j = item.to_json();
                    let sz = serde_json::to_string(&j).map_or(0, |s| s.len());
                    if acc_bytes + sz > max_bytes.saturating_sub(96) && !kept.is_empty() {
                        break;
                    }
                    acc_bytes += sz;
                    kept.push(j);
                }
                (
                    serde_json::json!({
                        "_truncated": true,
                        "total_items": items.len(),
                        "kept_items": kept.len(),
                        "items": kept,
                    }),
                    true,
                )
            }
            _ => {
                let preview = utf8_char_prefix(&serialized, max_bytes.saturating_sub(64).max(16));
                (
                    serde_json::json!({
                        "_truncated": true,
                        "total_bytes": serialized.len(),
                        "json_preview": preview,
                    }),
                    true,
                )
            }
        }
    }

    pub fn compare_order(&self, other: &Self) -> Option<std::cmp::Ordering> {
        match (self, other) {
            (Self::Int(a), Self::Int(b)) => Some(a.cmp(b)),
            (a, b) if a.as_f64().is_some() && b.as_f64().is_some() => {
                a.as_f64()?.partial_cmp(&b.as_f64()?)
            }
            (Self::Str(a), Self::Str(b)) => Some(a.cmp(b)),
            (Self::Bool(a), Self::Bool(b)) => Some(a.cmp(b)),
            _ => None,
        }
    }
}

impl fmt::Display for CodeActValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Null => f.write_str("null"),
            Self::Bool(b) => write!(f, "{b}"),
            Self::Int(i) => write!(f, "{i}"),
            Self::Float(v) => write!(f, "{v}"),
            Self::Str(s) => f.write_str(s),
            _ => f.write_str(&self.to_json().to_string()),
        }
    }
}

pub fn utf8_char_prefix(s: &str, max_chars: usize) -> String {
    for (count, (byte_idx, _)) in s.char_indices().enumerate() {
        if count == max_chars {
            return format!("{}...", &s[..byte_idx]);
        }
    }
    s.to_owned()
}
