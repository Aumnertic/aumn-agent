//! Instructor-Style Validation-Error Feedback Loop & Strict Constrained-Decoding Schema Adapter.
//!
//! Synthesizes token-efficient self-correction retry prompts pinpointing exact RFC 6901 JSON
//! Pointer violations, tracks retry convergence across attempts so cyclic identical errors
//! trigger [`crate::context_engine::router::AdaptiveModelRouter`] cascade tier escalation,
//! and transforms arbitrary Draft-2020-12 JSON Schemas into OpenAI / Anthropic `strict: true`
//! constrained-decoding wire schemas.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};

use super::validator::{ValidationReport, ValidationViolation};

/// Actionable self-correction retry packet emitted when structured output validation fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetryFeedbackPacket {
    pub attempt_number: usize,
    pub remaining_attempts: usize,
    pub failure_signature: String,
    /// True when the LLM repeated the exact same failure signature on consecutive attempts,
    /// signaling the caller/router to escalate to a stronger `ModelTier` or bump `thinking_tokens`.
    pub stuck_loop_recommend_tier_escalation: bool,
    pub violation_count: usize,
    pub prompt_text: String,
}

/// Stateful per-request retry tracker generating pinpoint self-correction feedback.
#[derive(Debug, Clone)]
pub struct ValidationFeedbackLoop {
    max_retries: usize,
    max_violations_in_prompt: usize,
    attempt_signatures: Vec<String>,
}

impl Default for ValidationFeedbackLoop {
    fn default() -> Self {
        Self::new(3, 10)
    }
}

impl ValidationFeedbackLoop {
    /// Creates a new retry loop allowing up to `max_retries` self-correction turns.
    pub const fn new(max_retries: usize, max_violations_in_prompt: usize) -> Self {
        Self {
            max_retries,
            max_violations_in_prompt,
            attempt_signatures: Vec::new(),
        }
    }

    /// Number of failed validation attempts recorded so far.
    pub fn attempts_recorded(&self) -> usize {
        self.attempt_signatures.len()
    }

    /// Resets retry state for a new request.
    pub fn reset(&mut self) {
        self.attempt_signatures.clear();
    }

    /// Records a failed [`ValidationReport`] (or JSON parse/repair error) and produces the next
    /// [`RetryFeedbackPacket`], or `None` if `max_retries` has been exhausted.
    pub fn next_retry_feedback(&mut self, report: &ValidationReport) -> Option<RetryFeedbackPacket> {
        if report.is_valid || self.attempt_signatures.len() >= self.max_retries {
            return None;
        }

        let sig = report.failure_signature();
        let repeated_identical = self
            .attempt_signatures
            .last()
            .is_some_and(|prev| prev == &sig);
        self.attempt_signatures.push(sig.clone());

        let attempt_number = self.attempt_signatures.len();
        let remaining_attempts = self.max_retries.saturating_sub(attempt_number);

        let prompt_text = render_violation_feedback_prompt(
            &report.violations,
            self.max_violations_in_prompt.max(1),
            attempt_number,
            self.max_retries,
        );

        Some(RetryFeedbackPacket {
            attempt_number,
            remaining_attempts,
            failure_signature: sig,
            stuck_loop_recommend_tier_escalation: repeated_identical,
            violation_count: report.violations.len(),
            prompt_text,
        })
    }

    /// Synthesizes a retry prompt when raw LLM output contained no parseable/repairable JSON at all.
    pub fn next_parse_failure_feedback(&mut self, parse_error: &str) -> Option<RetryFeedbackPacket> {
        if self.attempt_signatures.len() >= self.max_retries {
            return None;
        }
        let sig = "fatal_json_syntax_unrecoverable".to_owned();
        let repeated = self
            .attempt_signatures
            .last()
            .is_some_and(|prev| prev == &sig);
        self.attempt_signatures.push(sig.clone());
        let attempt_number = self.attempt_signatures.len();

        let prompt_text = format!(
            "<structured_output_validation_error attempt=\"{attempt_number}/{}\">\n\
             Your previous response could not be parsed as JSON: {parse_error}\n\
             Return ONLY a single valid RFC 8259 JSON value conforming to the requested schema with no conversational text.\n\
             </structured_output_validation_error>",
            self.max_retries
        );

        Some(RetryFeedbackPacket {
            attempt_number,
            remaining_attempts: self.max_retries.saturating_sub(attempt_number),
            failure_signature: sig,
            stuck_loop_recommend_tier_escalation: repeated,
            violation_count: 1,
            prompt_text,
        })
    }
}

fn render_violation_feedback_prompt(
    violations: &[ValidationViolation],
    cap: usize,
    attempt: usize,
    max_retries: usize,
) -> String {
    let mut out = String::with_capacity(1536);
    out.push_str(&format!(
        "<structured_output_validation_error attempt=\"{attempt}/{max_retries}\" total_violations=\"{}\">\n",
        violations.len()
    ));
    out.push_str("Your JSON output failed Draft-2020-12 JSON Schema validation at the following paths:\n");

    for (idx, v) in violations.iter().take(cap).enumerate() {
        let loc = if v.instance_pointer.is_empty() {
            "<root>"
        } else {
            v.instance_pointer.as_str()
        };
        out.push_str(&format!(
            "  {}. path `{loc}` [keyword `{}`]: expected {}, got `{}`. Fix: {}\n",
            idx + 1,
            v.keyword,
            v.expected,
            v.actual_preview,
            v.fix_hint
        ));
    }

    if violations.len() > cap {
        out.push_str(&format!(
            "  ... plus {} additional violation(s).\n",
            violations.len() - cap
        ));
    }
    out.push_str(
        "Respond with ONLY the corrected JSON document satisfying every constraint above.\n\
         </structured_output_validation_error>",
    );
    out
}

/// Report returned by [`StrictSchemaSanitizer::to_provider_strict_schema`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SanitizedStrictSchema {
    pub strict_schema: Value,
    pub lifted_constraint_annotations: Vec<String>,
}

/// Transforms rich Draft-2020-12 JSON Schemas into OpenAI / Anthropic `strict: true`
/// constrained-decoding subsets while preserving lifted constraints inside `description` text
/// so post-generation [`super::validator::JsonSchemaValidator`] still enforces full fidelity.
#[derive(Debug, Clone, Default)]
pub struct StrictSchemaSanitizer;

impl StrictSchemaSanitizer {
    /// Converts `raw_schema` into a constrained-decoding-compatible strict schema.
    pub fn to_provider_strict_schema(&self, raw_schema: &Value) -> SanitizedStrictSchema {
        let mut lifted = Vec::new();
        let transformed = sanitize_node(raw_schema, "#", &mut lifted);
        SanitizedStrictSchema {
            strict_schema: transformed,
            lifted_constraint_annotations: lifted,
        }
    }
}

const UNSUPPORTED_STRICT_KEYWORDS: &[&str] = &[
    "minLength",
    "maxLength",
    "pattern",
    "format",
    "minimum",
    "maximum",
    "exclusiveMinimum",
    "exclusiveMaximum",
    "multipleOf",
    "minItems",
    "maxItems",
    "uniqueItems",
    "minProperties",
    "maxProperties",
];

fn sanitize_node(val: &Value, path: &str, lifted: &mut Vec<String>) -> Value {
    let Some(obj) = val.as_object() else {
        return val.clone();
    };

    let mut clean = Map::new();
    let mut notes = Vec::new();

    for (k, v) in obj {
        if UNSUPPORTED_STRICT_KEYWORDS.contains(&k.as_str()) {
            let note = format!("{k}={v}");
            lifted.push(format!("{path}/{k}={v}"));
            notes.push(note);
            continue;
        }
        match k.as_str() {
            "properties" => {
                if let Some(props) = v.as_object() {
                    let mut new_props = Map::new();
                    let orig_req: Vec<&str> = obj
                        .get("required")
                        .and_then(Value::as_array)
                        .map(|a| a.iter().filter_map(Value::as_str).collect())
                        .unwrap_or_default();

                    for (pk, pv) in props {
                        let mut child = sanitize_node(pv, &format!("{path}/properties/{pk}"), lifted);
                        // In OpenAI strict mode, all properties must appear in `required`;
                        // optional properties are represented as nullable union types `["...", "null"]`.
                        if !orig_req.contains(&pk.as_str()) {
                            make_schema_nullable(&mut child);
                        }
                        new_props.insert(pk.clone(), child);
                    }
                    clean.insert("properties".to_owned(), Value::Object(new_props));
                }
            }
            "items" => {
                clean.insert(
                    "items".to_owned(),
                    sanitize_node(v, &format!("{path}/items"), lifted),
                );
            }
            "$defs" | "definitions" => {
                if let Some(defs) = v.as_object() {
                    let mut new_defs = Map::new();
                    for (dk, dv) in defs {
                        new_defs.insert(
                            dk.clone(),
                            sanitize_node(dv, &format!("{path}/{k}/{dk}"), lifted),
                        );
                    }
                    clean.insert(k.clone(), Value::Object(new_defs));
                }
            }
            "anyOf" | "allOf" | "oneOf" => {
                if let Some(arr) = v.as_array() {
                    let mapped: Vec<Value> = arr
                        .iter()
                        .enumerate()
                        .map(|(i, sub)| sanitize_node(sub, &format!("{path}/{k}/{i}"), lifted))
                        .collect();
                    clean.insert(k.clone(), Value::Array(mapped));
                }
            }
            "required" | "additionalProperties" => {}
            _ => {
                clean.insert(k.clone(), v.clone());
            }
        }
    }

    // Strict mode requires `additionalProperties: false` and `required` listing every key of `properties`.
    if clean.contains_key("properties")
        || clean.get("type").and_then(Value::as_str) == Some("object")
    {
        clean.insert("additionalProperties".to_owned(), Value::Bool(false));
        if let Some(props) = clean.get("properties").and_then(Value::as_object) {
            let all_keys: Vec<Value> = props.keys().cloned().map(Value::String).collect();
            clean.insert("required".to_owned(), Value::Array(all_keys));
        }
    }

    if !notes.is_empty() {
        let existing_desc = clean
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let annotation = format!("[Constraints: {}]", notes.join(", "));
        let merged = if existing_desc.is_empty() {
            annotation
        } else {
            format!("{existing_desc} {annotation}")
        };
        clean.insert("description".to_owned(), Value::String(merged));
    }

    Value::Object(clean)
}

fn make_schema_nullable(node: &mut Value) {
    let Some(obj) = node.as_object_mut() else {
        return;
    };
    match obj.get("type").cloned() {
        Some(Value::String(s)) if s != "null" => {
            obj.insert("type".to_owned(), json!([s, "null"]));
        }
        Some(Value::Array(mut arr)) => {
            if !arr.iter().any(|v| v.as_str() == Some("null")) {
                arr.push(Value::String("null".to_owned()));
                obj.insert("type".to_owned(), Value::Array(arr));
            }
        }
        _ => {}
    }
}
