//! Instructor / Outlines-Style Structured Output Validator & Streaming JSON Repair Engine.
//!
//! Submodules:
//! - [`schema_ast`]: Draft-2020-12 JSON Schema AST compiler with cycle-safe local `$ref` / `$defs`.
//! - [`format_checkers`]: Pure-Rust RFC-compliant semantic `format` validators (`date-time`, `date`,
//!   `time`, `duration`, `email`, `uri`, `uuid`, `ipv4`, `ipv6`, `hostname`, `json-pointer`, `regex`).
//! - [`validator`]: Full Draft-2020-12 subset pure-Rust schema validator collecting pinpoint RFC 6901
//!   instance violations and fix hints.
//! - [`streaming_parser`]: Incremental partial-JSON streaming state machine emitting valid partial
//!   `serde_json::Value` snapshots and newly closed JSON Pointers on arbitrary token deltas.
//! - [`extractor`]: Strips `<think>`/`<reasoning>` blocks and extracts candidate JSON blocks from
//!   conversational prose and Markdown ```` ```json ```` fences.
//! - [`repairer`]: Deterministic auto-repairer healing comments, single quotes, unquoted keys,
//!   Python `True`/`False`/`None`, trailing/missing commas, unescaped inner double quotes, and
//!   truncated brackets/braces.
//! - [`coercer`]: Schema-guided safe type coercer, `camelCase`/`snake_case` key normalizer, and
//!   schema `"default"` injector.
//! - [`feedback_loop`]: Token-lean self-correction retry prompt builder with stuck-loop tier
//!   escalation detection and OpenAI/Anthropic `strict: true` schema sanitizer.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_engine::Result;

pub mod coercer;
pub mod extractor;
pub mod feedback_loop;
pub mod format_checkers;
pub mod repairer;
pub mod schema_ast;
pub mod streaming_parser;
pub mod validator;

pub use coercer::{CoercerConfig, CoercionAction, SchemaGuidedCoercer};
pub use extractor::{ExtractedJsonCandidate, ExtractionSource, MarkdownJsonExtractor};
pub use feedback_loop::{
    RetryFeedbackPacket, SanitizedStrictSchema, StrictSchemaSanitizer, ValidationFeedbackLoop,
};
pub use format_checkers::validate_string_format;
pub use repairer::{JsonRepairOutcome, MalformedJsonRepairer, RepairAction};
pub use schema_ast::{
    AdditionalPropertiesRule, CompiledSchema, SchemaNode, SchemaNodeId, SchemaPrimitiveType,
    escape_json_pointer_token,
};
pub use streaming_parser::{PartialFieldPolicy, PartialJsonSnapshot, StreamingJsonParser};
pub use validator::{JsonSchemaValidator, ValidationReport, ValidationViolation};

/// Configuration for [`StructuredOutputEngine`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StructuredOutputConfig {
    pub enable_auto_repair: bool,
    pub enable_schema_coercion: bool,
    pub coercer: CoercerConfig,
    pub max_validation_retries: usize,
    pub max_violations_per_feedback: usize,
}

impl Default for StructuredOutputConfig {
    fn default() -> Self {
        Self {
            enable_auto_repair: true,
            enable_schema_coercion: true,
            coercer: CoercerConfig::default(),
            max_validation_retries: 3,
            max_violations_per_feedback: 10,
        }
    }
}

/// Complete outcome of processing a raw LLM completion through [`StructuredOutputEngine`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum StructuredOutputOutcome {
    /// Output parsed (with optional transparent repairs/coercions) and passed all Draft-2020-12 checks.
    Valid {
        value: Value,
        extraction_source: ExtractionSource,
        repairs_applied: Vec<RepairAction>,
        coercions_applied: Vec<CoercionAction>,
    },
    /// Output failed parsing or schema validation; `retry_feedback` provides the self-correction prompt
    /// while retries remain (`None` when retry budget is exhausted).
    Invalid {
        best_candidate_value: Option<Value>,
        validation_report: Option<ValidationReport>,
        parse_error: Option<String>,
        retry_feedback: Option<RetryFeedbackPacket>,
    },
}

/// End-to-end Instructor-style structured output pipeline bound to a pre-compiled [`CompiledSchema`].
#[derive(Debug, Clone)]
pub struct StructuredOutputEngine {
    schema: CompiledSchema,
    config: StructuredOutputConfig,
    extractor: MarkdownJsonExtractor,
    repairer: MalformedJsonRepairer,
    coercer: SchemaGuidedCoercer,
    validator: JsonSchemaValidator,
    feedback_loop: ValidationFeedbackLoop,
}

impl StructuredOutputEngine {
    /// Compiles `raw_json_schema` and initializes a stateful [`StructuredOutputEngine`].
    pub fn from_raw_schema(raw_json_schema: &Value, config: StructuredOutputConfig) -> Result<Self> {
        let schema = CompiledSchema::compile(raw_json_schema)?;
        Ok(Self::new(schema, config))
    }

    /// Initializes a [`StructuredOutputEngine`] from an already compiled [`CompiledSchema`].
    pub fn new(schema: CompiledSchema, config: StructuredOutputConfig) -> Self {
        let coercer = SchemaGuidedCoercer::new(config.coercer.clone());
        let feedback_loop = ValidationFeedbackLoop::new(
            config.max_validation_retries,
            config.max_violations_per_feedback,
        );
        Self {
            schema,
            config,
            extractor: MarkdownJsonExtractor,
            repairer: MalformedJsonRepairer,
            coercer,
            validator: JsonSchemaValidator::default(),
            feedback_loop,
        }
    }

    /// Borrows the compiled Draft-2020-12 schema AST.
    pub const fn compiled_schema(&self) -> &CompiledSchema {
        &self.schema
    }

    /// Resets retry attempt tracking for a fresh structured-output request.
    pub fn reset_retries(&mut self) {
        self.feedback_loop.reset();
    }

    /// Renders a provider-compatible `strict: true` constrained-decoding schema plus lifted annotations.
    pub fn export_provider_strict_schema(&self) -> SanitizedStrictSchema {
        StrictSchemaSanitizer.to_provider_strict_schema(self.schema.raw_root())
    }

    /// Processes a raw LLM text completion through extraction, auto-repair, schema-guided coercion,
    /// Draft-2020-12 validation, and self-correction feedback synthesis.
    pub fn process_completion(&mut self, raw_llm_output: &str) -> StructuredOutputOutcome {
        let candidates = self.extractor.extract_candidates(raw_llm_output);
        if candidates.is_empty() {
            let err_msg = "empty completion contained no JSON candidate".to_owned();
            let feedback = self.feedback_loop.next_parse_failure_feedback(&err_msg);
            return StructuredOutputOutcome::Invalid {
                best_candidate_value: None,
                validation_report: None,
                parse_error: Some(err_msg),
                retry_feedback: feedback,
            };
        }

        let mut best_failed: Option<(Value, ValidationReport)> = None;
        let mut last_parse_err: Option<String> = None;

        for cand in candidates {
            let parsed_and_repairs = if self.config.enable_auto_repair {
                self.repairer
                    .repair(&cand.payload)
                    .map(|r| (r.parsed_value, r.actions))
                    .map_err(|e| e.to_string())
            } else {
                serde_json::from_str::<Value>(&cand.payload)
                    .map(|v| (v, Vec::new()))
                    .map_err(|e| e.to_string())
            };

            let (mut value, repairs_applied) = match parsed_and_repairs {
                Ok(pair) => pair,
                Err(e) => {
                    last_parse_err = Some(e);
                    continue;
                }
            };

            let coercions_applied = if self.config.enable_schema_coercion {
                self.coercer.coerce(&self.schema, &mut value)
            } else {
                Vec::new()
            };

            let report = self.validator.validate(&self.schema, &value);
            if report.is_valid {
                return StructuredOutputOutcome::Valid {
                    value,
                    extraction_source: cand.source,
                    repairs_applied,
                    coercions_applied,
                };
            }

            let replace_best = best_failed
                .as_ref()
                .is_none_or(|(_, prev_rep)| report.violations.len() < prev_rep.violations.len());
            if replace_best {
                best_failed = Some((value, report));
            }
        }

        if let Some((best_val, best_report)) = best_failed {
            let retry_feedback = self.feedback_loop.next_retry_feedback(&best_report);
            StructuredOutputOutcome::Invalid {
                best_candidate_value: Some(best_val),
                validation_report: Some(best_report),
                parse_error: None,
                retry_feedback,
            }
        } else {
            let err_str =
                last_parse_err.unwrap_or_else(|| "unable to parse any JSON candidate".to_owned());
            let retry_feedback = self.feedback_loop.next_parse_failure_feedback(&err_str);
            StructuredOutputOutcome::Invalid {
                best_candidate_value: None,
                validation_report: None,
                parse_error: Some(err_str),
                retry_feedback,
            }
        }
    }
}

/// Incremental streaming decoder pairing [`StreamingJsonParser`] with final [`CompiledSchema`] validation.
#[derive(Debug, Clone)]
pub struct StreamingStructuredDecoder {
    parser: StreamingJsonParser,
    schema: CompiledSchema,
    validator: JsonSchemaValidator,
}

impl StreamingStructuredDecoder {
    /// Creates a new streaming structured decoder for `schema`.
    pub fn new(schema: CompiledSchema, policy: PartialFieldPolicy) -> Self {
        Self {
            parser: StreamingJsonParser::new(policy),
            schema,
            validator: JsonSchemaValidator::default(),
        }
    }

    /// Feeds a streaming token chunk, returning the latest [`PartialJsonSnapshot`] and (once
    /// `snapshot.is_complete == true`) the final [`ValidationReport`].
    pub fn push_delta(&mut self, delta: &str) -> (PartialJsonSnapshot, Option<ValidationReport>) {
        let snap = self.parser.feed_chunk(delta);
        let final_report = if snap.is_complete {
            snap.value
                .as_ref()
                .map(|v| self.validator.validate(&self.schema, v))
        } else {
            None
        };
        (snap, final_report)
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    fn complex_draft_2020_12_schema() -> Value {
        json!({
            "$schema": "https://json-schema.org/draft/2020-12/schema",
            "type": "object",
            "additionalProperties": false,
            "required": ["task_id", "owner_email", "created_at", "priority", "steps", "root_node"],
            "dependentRequired": {
                "deadline": ["approver_uuid"]
            },
            "properties": {
                "task_id": {
                    "type": "string",
                    "pattern": "^TASK-[0-9]{3,}$"
                },
                "owner_email": {
                    "type": "string",
                    "format": "email"
                },
                "created_at": {
                    "type": "string",
                    "format": "date-time"
                },
                "priority": {
                    "type": "string",
                    "enum": ["low", "medium", "high"]
                },
                "retry_limit": {
                    "type": "integer",
                    "minimum": 0,
                    "maximum": 10,
                    "multipleOf": 2,
                    "default": 4
                },
                "deadline": {
                    "type": "string",
                    "format": "date"
                },
                "approver_uuid": {
                    "type": "string",
                    "format": "uuid"
                },
                "tuple_coords": {
                    "type": "array",
                    "prefixItems": [
                        { "type": "number" },
                        { "type": "number" }
                    ],
                    "items": false
                },
                "steps": {
                    "type": "array",
                    "minItems": 1,
                    "uniqueItems": true,
                    "items": { "type": "string", "minLength": 3 }
                },
                "root_node": { "$ref": "#/$defs/AstNode" }
            },
            "if": {
                "properties": { "priority": { "const": "high" } },
                "required": ["priority"]
            },
            "then": {
                "required": ["deadline"]
            },
            "$defs": {
                "AstNode": {
                    "type": "object",
                    "required": ["label"],
                    "additionalProperties": false,
                    "properties": {
                        "label": { "type": "string", "minLength": 1 },
                        "children": {
                            "type": "array",
                            "items": { "$ref": "#/$defs/AstNode" }
                        }
                    }
                }
            }
        })
    }

    #[test]
    fn draft_2020_12_validator_checks_recursive_refs_tuples_formats_and_conditionals() {
        let compiled = CompiledSchema::compile(&complex_draft_2020_12_schema()).expect("compile");
        let validator = JsonSchemaValidator::default();

        let valid_doc = json!({
            "task_id": "TASK-104",
            "owner_email": "alice@aumnertic.dev",
            "created_at": "2024-02-29T12:30:00Z", // valid leap-year date!
            "priority": "high",
            "retry_limit": 6,
            "deadline": "2026-12-31",
            "approver_uuid": "550e8400-e29b-41d4-a716-446655440000",
            "tuple_coords": [37.77, -122.41],
            "steps": ["compile", "verify"],
            "root_node": {
                "label": "root",
                "children": [
                    { "label": "leaf_a", "children": [] },
                    { "label": "leaf_b" }
                ]
            }
        });
        let ok_rep = validator.validate(&compiled, &valid_doc);
        assert!(ok_rep.is_valid, "unexpected violations: {:?}", ok_rep.violations);

        // Now trigger multiple violations simultaneously:
        // - invalid non-leap Feb 29 date (`2025-02-29`)
        // - odd `retry_limit: 5` (violates `multipleOf: 2`)
        // - 3rd element in `tuple_coords` (violates `items: false` beyond 2 `prefixItems`)
        // - `priority: "high"` with `deadline` present but missing `approver_uuid` (`dependentRequired`)
        // - recursive child `AstNode` with empty `"label": ""`
        let bad_doc = json!({
            "task_id": "TASK-104",
            "owner_email": "not-an-email",
            "created_at": "2025-02-29T12:30:00Z",
            "priority": "high",
            "retry_limit": 5,
            "deadline": "2026-12-31",
            "tuple_coords": [1.0, 2.0, 3.0],
            "steps": ["dup", "dup"],
            "root_node": {
                "label": "root",
                "children": [{ "label": "" }]
            }
        });
        let bad_rep = validator.validate(&compiled, &bad_doc);
        assert!(!bad_rep.is_valid);
        let pointers: Vec<&str> = bad_rep
            .violations
            .iter()
            .map(|v| v.instance_pointer.as_str())
            .collect();
        assert!(pointers.contains(&"/owner_email"));
        assert!(pointers.contains(&"/created_at"));
        assert!(pointers.contains(&"/retry_limit"));
        assert!(pointers.contains(&"/tuple_coords/2"));
        assert!(pointers.contains(&"/steps"));
        assert!(pointers.contains(&"/root_node/children/0/label"));
        assert!(bad_rep.violations.iter().any(|v| v.keyword == "dependentRequired"));
    }

    #[test]
    fn engine_repairs_broken_markdown_llm_json_with_unescaped_quotes_and_coerces_types() {
        let mut engine = StructuredOutputEngine::from_raw_schema(
            &complex_draft_2020_12_schema(),
            StructuredOutputConfig::default(),
        )
        .expect("engine");

        // Deliberately messy real-world LLM output:
        // - `<think>` block containing dummy JSON `{ "wrong": true }`
        // - unclosed ```json fence
        // - `//` comments, unquoted keys, single-quoted strings, camelCase key `ownerEmail`
        // - unescaped inner double quotes inside `"root"` label: `"call "compile" now"`
        // - stringified integer `"6"` for `retry_limit`, uppercase enum `"LOW"`, scalar `"build_all"` for `steps` array
        // - missing default `retry_limit` test or trailing commas + missing closing `}`
        let broken_llm = r#"
<think>
Let me draft an example first: {"wrong": 123}
</think>
Here is the structured payload you requested:
```json
{
  // Task identifier
  task_id: 'TASK-909',
  "ownerEmail": "dev@aumnertic.io",
  created_at: "2026-12-25T11:30:00Z",
  priority: "LOW",
  retry_limit: "6",
  steps: "run_checks",
  root_node: {
    "label": "execute "cargo check" pipeline",
  },
"#;

        let outcome = engine.process_completion(broken_llm);
        let StructuredOutputOutcome::Valid {
            value,
            repairs_applied,
            coercions_applied,
            ..
        } = outcome
        else {
            panic!("expected repair+coercion to produce Valid outcome, got: {outcome:?}");
        };

        assert!(!repairs_applied.is_empty());
        assert!(!coercions_applied.is_empty());
        assert_eq!(value["task_id"], json!("TASK-909"));
        assert_eq!(value["owner_email"], json!("dev@aumnertic.io"));
        assert_eq!(value["priority"], json!("low"));
        assert_eq!(value["retry_limit"], json!(6));
        assert_eq!(value["steps"], json!(["run_checks"]));
        assert_eq!(
            value["root_node"]["label"],
            json!("execute \"cargo check\" pipeline")
        );
    }

    #[test]
    fn streaming_partial_json_parser_autocompletes_every_token_boundary() {
        let schema = CompiledSchema::compile(&json!({
            "type": "object",
            "required": ["title", "ok", "items"],
            "properties": {
                "title": { "type": "string" },
                "ok": { "type": "boolean" },
                "items": { "type": "array", "items": { "type": "integer" } }
            }
        }))
        .expect("compile");

        let mut decoder = StreamingStructuredDecoder::new(schema, PartialFieldPolicy::OmitPendingKey);
        let stream_chunks = [
            "```json\n{\"ti",
            "tle\": \"Hel",
            "lo \\u004",
            "1\", \"o",
            "k\": tru",
            "e, \"items\": [10, 2",
            "5, 42]}",
        ];

        let mut intermediate_snapshots = Vec::new();
        let mut final_report = None;
        for chunk in stream_chunks {
            let (snap, rep) = decoder.push_delta(chunk);
            assert!(snap.value.is_some(), "chunk `{chunk}` must yield valid partial Value");
            if let Some(r) = rep {
                final_report = Some(r);
            }
            intermediate_snapshots.push(snap);
        }

        // After chunk 1 (`{"ti`), pending key is omitted -> `{}`
        assert_eq!(intermediate_snapshots[0].value, Some(json!({})));
        // After chunk 2 (`tle": "Hel`), partial string autocompletes -> `{"title": "Hel"}`
        assert_eq!(intermediate_snapshots[1].value, Some(json!({"title": "Hel"})));
        // After chunk 4 (`k": tru`), partial boolean autocompletes -> `{"title": "Hello A", "ok": true}`
        assert_eq!(
            intermediate_snapshots[4].value,
            Some(json!({"title": "Hello A", "ok": true}))
        );
        // Final snapshot is complete and passes Draft-2020-12 schema validation!
        let last = intermediate_snapshots.last().expect("last");
        assert!(last.is_complete);
        assert_eq!(
            last.value,
            Some(json!({"title": "Hello A", "ok": true, "items": [10, 25, 42]}))
        );
        assert!(final_report.expect("final validation").is_valid);
    }

    #[test]
    fn feedback_loop_detects_stuck_retries_and_sanitizes_strict_provider_schemas() {
        let mut engine = StructuredOutputEngine::from_raw_schema(
            &complex_draft_2020_12_schema(),
            StructuredOutputConfig::default(),
        )
        .expect("engine");

        let strict_export = engine.export_provider_strict_schema();
        assert_eq!(strict_export.strict_schema["additionalProperties"], json!(false));
        assert!(!strict_export.lifted_constraint_annotations.is_empty());

        let invalid_attempt = r#"{"task_id": "BAD"}"#;
        let out1 = engine.process_completion(invalid_attempt);
        let StructuredOutputOutcome::Invalid {
            retry_feedback: Some(fb1),
            ..
        } = out1
        else {
            panic!("expected retry feedback 1");
        };
        assert_eq!(fb1.attempt_number, 1);
        assert!(!fb1.stuck_loop_recommend_tier_escalation);
        assert!(fb1.prompt_text.contains("/task_id"));

        // Repeating the exact same violation signature on attempt 2 flags tier escalation!
        let out2 = engine.process_completion(invalid_attempt);
        let StructuredOutputOutcome::Invalid {
            retry_feedback: Some(fb2),
            ..
        } = out2
        else {
            panic!("expected retry feedback 2");
        };
        assert_eq!(fb2.attempt_number, 2);
        assert!(fb2.stuck_loop_recommend_tier_escalation);
    }
}
