//! Unified Telemetry Query & Aggregation Engine (`TelemetryQueryEngine`).
//!
//! Executes `TelemetryQuery` DSL statements over either in-memory `&[SpanData]`
//! collections or persistent `SqliteSpanStore` databases (combining parameterized
//! SQL index pushdown with full AST evaluation for arbitrary nested attributes,
//! regexes, `HAS_EVENT`, and `P95`/`P99` quantile aggregations).

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::observability::ids::TraceId;
use crate::observability::query_parser::{
    AggFunc, CompareOp, PredicateExpr, QueryLiteral, QueryParseError, SqlParamValue,
    TelemetryQuery, compile_sqlite_pushdown,
};
use crate::observability::semconv::AttributeValue;
use crate::observability::span::{SpanData, SpanStatus};
use crate::observability::span_store::SqliteSpanStore;

/// Result row emitted by `TelemetryQueryEngine::execute_*`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryResultRow {
    pub fields: BTreeMap<String, Value>,
}

/// Complete tabular result returned from a Telemetry DSL query execution.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QueryExecutionResult {
    pub matched_span_count: usize,
    pub used_sql_exact_pushdown: bool,
    pub rows: Vec<QueryResultRow>,
    pub matched_spans: Vec<SpanData>,
}

/// Extracted dynamic value for a DSL field lookup against a `SpanData`.
#[derive(Debug, Clone, PartialEq)]
enum ResolvedField {
    Str(String),
    Int(i64),
    Float(f64),
    Bool(bool),
}

impl ResolvedField {
    fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Int(v) => Some(*v as f64),
            Self::Float(v) => Some(*v),
            _ => None,
        }
    }

    fn to_key_string(&self) -> String {
        match self {
            Self::Str(s) => s.clone(),
            Self::Int(v) => v.to_string(),
            Self::Float(v) => format!("{v:.4}"),
            Self::Bool(b) => b.to_string(),
        }
    }

    fn to_json_value(&self) -> Value {
        match self {
            Self::Str(s) => Value::String(s.clone()),
            Self::Int(v) => json!(v),
            Self::Float(v) => json!(v),
            Self::Bool(b) => Value::Bool(*b),
        }
    }
}

/// Resolve built-in span properties (`trace_id`, `duration`, `status`, `model`, `input_tokens`, ...)
/// or arbitrary `span.attributes` / `span.resource` keys!
fn resolve_span_field(span: &SpanData, field: &str) -> Option<ResolvedField> {
    let summary = span.extract_genai_summary();
    match field {
        "trace_id" => Some(ResolvedField::Str(span.trace_id.to_hex())),
        "span_id" => Some(ResolvedField::Str(span.span_id.to_hex())),
        "parent_span_id" => span.parent_span_id.map(|p| ResolvedField::Str(p.to_hex())),
        "name" | "span.name" => Some(ResolvedField::Str(span.name.clone())),
        "kind" | "span.kind" => Some(ResolvedField::Str(span.kind.as_str().to_owned())),
        "status" | "otel.status_code" => {
            let s = match span.status {
                SpanStatus::Unset => "UNSET",
                SpanStatus::Ok => "OK",
                SpanStatus::Error { .. } => "ERROR",
            };
            Some(ResolvedField::Str(s.to_owned()))
        }
        "error.message" | "error_message" => {
            span.status.message().map(|m| ResolvedField::Str(m.to_owned()))
        }
        "duration" | "duration_ns" => {
            Some(ResolvedField::Int(i64::try_from(span.duration_ns()).unwrap_or(i64::MAX)))
        }
        "duration_ms" => Some(ResolvedField::Float(span.duration_ms())),
        "start_time_ns" => Some(ResolvedField::Int(
            i64::try_from(span.start_time_unix_nano).unwrap_or(i64::MAX),
        )),
        "end_time_ns" => Some(ResolvedField::Int(
            i64::try_from(span.end_time_unix_nano).unwrap_or(i64::MAX),
        )),
        "service.name" | "service_name" => {
            Some(ResolvedField::Str(span.resource.service_name.clone()))
        }
        "system" => summary.system.map(ResolvedField::Str),
        "operation" => summary.operation.map(ResolvedField::Str),
        "model" => summary.model.map(ResolvedField::Str),
        "tool.name" | "tool_name" => summary.tool_name.map(ResolvedField::Str),
        "agent.name" | "agent_name" => summary.agent_name.map(ResolvedField::Str),
        "conversation_id" => summary.conversation_id.map(ResolvedField::Str),
        "input_tokens" => Some(ResolvedField::Int(summary.usage.input_tokens as i64)),
        "output_tokens" => Some(ResolvedField::Int(summary.usage.output_tokens as i64)),
        "reasoning_tokens" => Some(ResolvedField::Int(summary.usage.reasoning_tokens as i64)),
        "total_tokens" => Some(ResolvedField::Int(summary.usage.total_tokens() as i64)),
        other => span.attributes.get(other).and_then(|attr| match attr {
            AttributeValue::String(s) => Some(ResolvedField::Str(s.clone())),
            AttributeValue::I64(i) => Some(ResolvedField::Int(*i)),
            AttributeValue::F64(f) => Some(ResolvedField::Float(*f)),
            AttributeValue::Bool(b) => Some(ResolvedField::Bool(*b)),
            _ => None,
        }),
    }
}

/// Evaluate a `PredicateExpr` against a single `SpanData` in-memory.
pub fn evaluate_predicate(expr: &PredicateExpr, span: &SpanData) -> bool {
    match expr {
        PredicateExpr::Not(inner) => !evaluate_predicate(inner, span),
        PredicateExpr::And(a, b) => evaluate_predicate(a, span) && evaluate_predicate(b, span),
        PredicateExpr::Or(a, b) => evaluate_predicate(a, span) || evaluate_predicate(b, span),
        PredicateExpr::Exists { field } => resolve_span_field(span, field).is_some(),
        PredicateExpr::HasEvent { event_name } => {
            span.events.iter().any(|ev| ev.name == *event_name)
        }
        PredicateExpr::InList {
            field,
            negated,
            values,
        } => {
            let Some(actual) = resolve_span_field(span, field) else {
                return false;
            };
            let hit = values
                .iter()
                .any(|lit| compare_field_literal(&actual, CompareOp::Eq, lit));
            if *negated { !hit } else { hit }
        }
        PredicateExpr::Compare { field, op, value } => {
            if matches!(value, QueryLiteral::Null) {
                let exists = resolve_span_field(span, field).is_some();
                return match op {
                    CompareOp::Eq => !exists,
                    CompareOp::NotEq => exists,
                    _ => false,
                };
            }
            let Some(actual) = resolve_span_field(span, field) else {
                return false;
            };
            compare_field_literal(&actual, *op, value)
        }
    }
}

fn compare_field_literal(actual: &ResolvedField, op: CompareOp, lit: &QueryLiteral) -> bool {
    match (actual, lit) {
        (ResolvedField::Str(a), QueryLiteral::String(b)) => match op {
            CompareOp::Eq => a.eq_ignore_ascii_case(b) || a == b,
            CompareOp::NotEq => a != b,
            CompareOp::Lt => a < b,
            CompareOp::LtEq => a <= b,
            CompareOp::Gt => a > b,
            CompareOp::GtEq => a >= b,
            CompareOp::Contains => a.contains(b.as_str()),
            CompareOp::StartsWith => a.starts_with(b.as_str()),
            CompareOp::RegexMatch => Regex::new(b).is_ok_and(|re| re.is_match(a)),
        },
        (ResolvedField::Bool(a), QueryLiteral::Bool(b)) => match op {
            CompareOp::Eq => a == b,
            CompareOp::NotEq => a != b,
            _ => false,
        },
        _ => {
            let (Some(lhs), Some(rhs)) = (actual.as_f64(), lit.as_f64()) else {
                return false;
            };
            match op {
                CompareOp::Eq => (lhs - rhs).abs() <= f64::EPSILON,
                CompareOp::NotEq => (lhs - rhs).abs() > f64::EPSILON,
                CompareOp::Lt => lhs < rhs,
                CompareOp::LtEq => lhs <= rhs,
                CompareOp::Gt => lhs > rhs,
                CompareOp::GtEq => lhs >= rhs,
                _ => false,
            }
        }
    }
}

/// Stateless Telemetry Query & Aggregation Engine.
#[derive(Debug, Default, Clone, Copy)]
pub struct TelemetryQueryEngine;

impl TelemetryQueryEngine {
    pub fn execute_str_on_spans(
        query_dsl: &str,
        spans: &[SpanData],
    ) -> Result<QueryExecutionResult, QueryParseError> {
        let query = TelemetryQuery::parse(query_dsl)?;
        Ok(Self::execute_on_spans(&query, spans, false))
    }

    pub fn execute_on_spans(
        query: &TelemetryQuery,
        spans: &[SpanData],
        used_sql_exact_pushdown: bool,
    ) -> QueryExecutionResult {
        let filtered: Vec<SpanData> = spans
            .iter()
            .filter(|s| {
                query
                    .filter
                    .as_ref()
                    .is_none_or(|pred| evaluate_predicate(pred, s))
            })
            .cloned()
            .collect();

        let matched_span_count = filtered.len();

        let is_grouped_or_agg = !query.group_by.is_empty() || !query.aggregations.is_empty();
        let mut rows = if is_grouped_or_agg {
            compute_grouped_rows(query, &filtered)
        } else {
            compute_projected_rows(query, &filtered)
        };

        if let Some(ref ord) = query.order_by {
            rows.sort_by(|ra, rb| {
                let cmp = compare_json_cells(ra.fields.get(&ord.field), rb.fields.get(&ord.field));
                if ord.descending { cmp.reverse() } else { cmp }
            });
        }

        if query.offset > 0 {
            if query.offset >= rows.len() {
                rows.clear();
            } else {
                rows.drain(0..query.offset);
            }
        }
        if let Some(limit) = query.limit {
            rows.truncate(limit);
        }

        let mut out_spans = filtered;
        if !is_grouped_or_agg {
            if query.offset >= out_spans.len() {
                out_spans.clear();
            } else if query.offset > 0 {
                out_spans.drain(0..query.offset);
            }
            if let Some(limit) = query.limit {
                out_spans.truncate(limit);
            }
        }

        QueryExecutionResult {
            matched_span_count,
            used_sql_exact_pushdown,
            rows,
            matched_spans: out_spans,
        }
    }

    /// Execute a DSL query against `SqliteSpanStore`, pushing indexed predicates into SQLite
    /// and running post-filter + grouping/percentile aggregation over candidate rows!
    pub fn execute_on_sqlite(
        query_dsl: &str,
        store: &SqliteSpanStore,
    ) -> anyhow::Result<QueryExecutionResult> {
        let query = TelemetryQuery::parse(query_dsl)?;
        let pushdown = compile_sqlite_pushdown(query.filter.as_ref());

        // Fetch matching candidate spans via parameterized SQLite query on `SqliteSpanStore`
        let candidates = query_sqlite_candidates(store, &pushdown.where_sql, &pushdown.params)?;
        Ok(Self::execute_on_spans(
            &query,
            &candidates,
            pushdown.exact_pushdown,
        ))
    }

    /// Find all distinct `TraceId`s where AT LEAST ONE span satisfies `predicate_dsl`.
    pub fn find_matching_traces(
        predicate_dsl: &str,
        spans: &[SpanData],
    ) -> Result<Vec<TraceId>, QueryParseError> {
        let res = Self::execute_str_on_spans(predicate_dsl, spans)?;
        let mut trace_ids: Vec<TraceId> = res.matched_spans.iter().map(|s| s.trace_id).collect();
        trace_ids.sort_unstable();
        trace_ids.dedup();
        Ok(trace_ids)
    }
}

fn compute_projected_rows(query: &TelemetryQuery, spans: &[SpanData]) -> Vec<QueryResultRow> {
    let cols: Vec<&str> = if query.select_fields.is_empty() {
        vec!["trace_id", "span_id", "name", "model", "duration_ms", "status"]
    } else {
        query.select_fields.iter().map(String::as_str).collect()
    };

    spans
        .iter()
        .map(|span| {
            let mut fields = BTreeMap::new();
            for &col in &cols {
                let val = resolve_span_field(span, col)
                    .map(|r| r.to_json_value())
                    .unwrap_or(Value::Null);
                fields.insert(col.to_owned(), val);
            }
            QueryResultRow { fields }
        })
        .collect()
}

fn compute_grouped_rows(query: &TelemetryQuery, spans: &[SpanData]) -> Vec<QueryResultRow> {
    let mut groups: BTreeMap<Vec<String>, Vec<&SpanData>> = BTreeMap::new();
    for span in spans {
        let key: Vec<String> = query
            .group_by
            .iter()
            .map(|g| {
                resolve_span_field(span, g)
                    .map(|r| r.to_key_string())
                    .unwrap_or_else(|| "null".to_owned())
            })
            .collect();
        groups.entry(key).or_default().push(span);
    }

    if groups.is_empty() && query.group_by.is_empty() {
        groups.insert(Vec::new(), Vec::new());
    }

    let mut rows = Vec::with_capacity(groups.len());
    for (group_vals, members) in groups {
        let mut fields = BTreeMap::new();
        for (g_col, g_val) in query.group_by.iter().zip(group_vals.into_iter()) {
            fields.insert(g_col.clone(), Value::String(g_val));
        }

        if query.aggregations.is_empty() {
            fields.insert("count".to_owned(), json!(members.len()));
        } else {
            for agg in &query.aggregations {
                let val = evaluate_aggregation(agg.func, agg.target_field.as_deref(), &members);
                fields.insert(agg.alias.clone(), val);
            }
        }
        rows.push(QueryResultRow { fields });
    }
    rows
}

fn evaluate_aggregation(func: AggFunc, target_field: Option<&str>, spans: &[&SpanData]) -> Value {
    if func == AggFunc::Count {
        let cnt = match target_field {
            None => spans.len(),
            Some(f) => spans
                .iter()
                .filter(|s| resolve_span_field(s, f).is_some())
                .count(),
        };
        return json!(cnt);
    }

    let Some(field) = target_field else {
        return Value::Null;
    };
    let mut nums: Vec<f64> = spans
        .iter()
        .filter_map(|s| resolve_span_field(s, field).and_then(|v| v.as_f64()))
        .filter(|v| v.is_finite())
        .collect();

    if nums.is_empty() {
        return json!(0.0);
    }

    match func {
        AggFunc::Sum => json!(nums.iter().sum::<f64>()),
        AggFunc::Avg => json!(nums.iter().sum::<f64>() / (nums.len() as f64)),
        AggFunc::Min => json!(nums.iter().copied().fold(f64::INFINITY, f64::min)),
        AggFunc::Max => json!(nums.iter().copied().fold(f64::NEG_INFINITY, f64::max)),
        AggFunc::P95 => json!(nearest_rank_quantile(&mut nums, 0.95)),
        AggFunc::P99 => json!(nearest_rank_quantile(&mut nums, 0.99)),
        AggFunc::Count => unreachable!(),
    }
}

fn nearest_rank_quantile(nums: &mut [f64], q: f64) -> f64 {
    nums.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
    let idx = (((nums.len() as f64) * q).ceil() as usize)
        .saturating_sub(1)
        .min(nums.len() - 1);
    nums[idx]
}

fn compare_json_cells(a: Option<&Value>, b: Option<&Value>) -> std::cmp::Ordering {
    match (a.and_then(Value::as_f64), b.and_then(Value::as_f64)) {
        (Some(fa), Some(fb)) => fa.partial_cmp(&fb).unwrap_or(std::cmp::Ordering::Equal),
        _ => {
            let sa = a.and_then(Value::as_str).unwrap_or("");
            let sb = b.and_then(Value::as_str).unwrap_or("");
            sa.cmp(sb)
        }
    }
}

fn query_sqlite_candidates(
    store: &SqliteSpanStore,
    where_sql: &str,
    params: &[SqlParamValue],
) -> anyhow::Result<Vec<SpanData>> {
    store.query_spans_where(where_sql, params)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::collector::TraceCollector;
    use crate::observability::semconv::{ChatSpanAttributes, GenAiSystem, GenAiTokenUsage};
    use crate::observability::span::SpanKind;
    use crate::observability::span_store::SqliteSpanProcessor;
    use std::sync::Arc;

    #[test]
    fn query_engine_executes_filters_and_grouped_aggregations_on_memory_and_sqlite() {
        let store = SqliteSpanStore::open_in_memory().unwrap();
        let collector = TraceCollector::default();
        collector.add_processor(Arc::new(SqliteSpanProcessor::new(store.clone())));

        for (model, in_tok, dur_ms) in [
            ("claude-sonnet-4", 1000u64, 300u64),
            ("claude-sonnet-4", 2000, 500),
            ("gpt-4.1", 800, 100),
        ] {
            let mut chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, model);
            chat.usage = Some(GenAiTokenUsage::new(in_tok, 200));
            let s = collector.start_span_at(
                format!("gen_ai.chat {model}"),
                SpanKind::Client,
                None,
                chat.to_attribute_map(),
                Vec::new(),
                1_000_000,
            );
            s.end_at(1_000_000 + dur_ms * 1_000_000);
        }

        let dsl = r#"SELECT COUNT(*), SUM(input_tokens), P95(duration_ms)
                     WHERE duration >= 200ms
                     GROUP BY model
                     ORDER BY sum_input_tokens DESC"#;
        let res = TelemetryQueryEngine::execute_on_sqlite(dsl, &store).unwrap();
        assert!(res.used_sql_exact_pushdown);
        assert_eq!(res.matched_span_count, 2);
        assert_eq!(res.rows.len(), 1);
        assert_eq!(res.rows[0].fields["model"].as_str(), Some("claude-sonnet-4"));
        assert_eq!(res.rows[0].fields["sum_input_tokens"].as_f64(), Some(3000.0));
    }
}
