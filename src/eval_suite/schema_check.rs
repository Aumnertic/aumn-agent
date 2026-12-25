use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::grader::{GradeResult, Grader, GradingContext};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaViolation {
    pub instance_pointer: String,
    pub schema_keyword: String,
    pub message: String,
}

/// Pure-Rust JSON Schema Draft-2020-12 subset validator with local `$ref` resolution and Markdown fence extraction.
#[derive(Debug, Clone)]
pub struct JsonSchemaGrader {
    pub name: String,
    root_schema: Value,
    allow_markdown_fences: bool,
}

impl JsonSchemaGrader {
    pub fn new(name: impl Into<String>, root_schema: Value) -> EvalResult<Self> {
        if !root_schema.is_object() && !root_schema.is_boolean() {
            return Err(EvalSuiteError::Grader {
                grader: "json_schema".to_string(),
                code: EvalErrorCode::GraderInvalidConfig,
                reason: "root JSON Schema must be an object or boolean".to_string(),
            });
        }
        Ok(Self {
            name: name.into(),
            root_schema,
            allow_markdown_fences: true,
        })
    }

    pub fn with_markdown_fences(mut self, allow: bool) -> Self {
        self.allow_markdown_fences = allow;
        self
    }

    pub fn validate_value(&self, instance: &Value) -> Vec<SchemaViolation> {
        let mut violations = Vec::new();
        validate_node(
            &self.root_schema,
            &self.root_schema,
            instance,
            "",
            0,
            &mut violations,
        );
        violations
    }
}

impl Grader for JsonSchemaGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let json_slice = if self.allow_markdown_fences {
            extract_json_payload(&ctx.candidate_output)
        } else {
            ctx.candidate_output.trim()
        };

        let parsed: Value = match serde_json::from_str(json_slice) {
            Ok(v) => v,
            Err(err) => {
                return Ok(GradeResult::fail(
                    &self.name,
                    0.0,
                    format!("candidate output is not valid JSON: {err}"),
                ));
            }
        };

        let violations = self.validate_value(&parsed);
        if violations.is_empty() {
            Ok(GradeResult::pass(
                &self.name,
                1.0,
                "JSON payload satisfied all schema constraints",
            ))
        } else {
            let summary = violations
                .iter()
                .take(4)
                .map(|v| {
                    let loc = if v.instance_pointer.is_empty() {
                        "/"
                    } else {
                        v.instance_pointer.as_str()
                    };
                    format!("{loc} [{}]: {}", v.schema_keyword, v.message)
                })
                .collect::<Vec<_>>()
                .join("; ");
            let score = (1.0 / (1.0 + violations.len() as f64)).clamp(0.0, 0.85);
            Ok(GradeResult::fail(
                &self.name,
                score,
                format!("{} schema violation(s): {summary}", violations.len()),
            ))
        }
    }
}

/// Extracts JSON object/array from surrounding prose or ```json fenced Markdown blocks.
pub fn extract_json_payload(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(fence_start) = trimmed.find("```") {
        let after_ticks = &trimmed[fence_start + 3..];
        let body_start = after_ticks.find('\n').map(|idx| idx + 1).unwrap_or(0);
        let rest = &after_ticks[body_start..];
        if let Some(fence_end) = rest.find("```") {
            return rest[..fence_end].trim();
        }
    }
    trimmed
}

fn validate_node(
    root: &Value,
    schema: &Value,
    instance: &Value,
    pointer: &str,
    depth: usize,
    violations: &mut Vec<SchemaViolation>,
) {
    const MAX_REF_DEPTH: usize = 32;
    if depth > MAX_REF_DEPTH {
        violations.push(SchemaViolation {
            instance_pointer: pointer.to_owned(),
            schema_keyword: "$ref".to_string(),
            message: "maximum schema recursion depth exceeded".to_string(),
        });
        return;
    }

    if let Some(b) = schema.as_bool() {
        if !b {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "boolean_schema".to_string(),
                message: "boolean `false` schema rejects all instances".to_string(),
            });
        }
        return;
    }

    let Some(obj) = schema.as_object() else {
        return;
    };

    if let Some(ref_uri) = obj.get("$ref").and_then(Value::as_str) {
        if let Some(local_ptr) = ref_uri.strip_prefix('#') {
            if let Some(target_schema) = root.pointer(local_ptr) {
                validate_node(root, target_schema, instance, pointer, depth + 1, violations);
            } else {
                violations.push(SchemaViolation {
                    instance_pointer: pointer.to_owned(),
                    schema_keyword: "$ref".to_string(),
                    message: format!("unresolved local $ref `{ref_uri}`"),
                });
            }
        }
    }

    if let Some(type_spec) = obj.get("type")
        && !matches_type_spec(type_spec, instance)
    {
        violations.push(SchemaViolation {
            instance_pointer: pointer.to_owned(),
            schema_keyword: "type".to_string(),
            message: format!("expected type {type_spec}, got {}", json_type_name(instance)),
        });
        return;
    }

    if let Some(const_val) = obj.get("const")
        && instance != const_val
    {
        violations.push(SchemaViolation {
            instance_pointer: pointer.to_owned(),
            schema_keyword: "const".to_string(),
            message: format!("expected const {const_val}, got {instance}"),
        });
    }

    if let Some(enum_arr) = obj.get("enum").and_then(Value::as_array)
        && !enum_arr.iter().any(|item| item == instance)
    {
        violations.push(SchemaViolation {
            instance_pointer: pointer.to_owned(),
            schema_keyword: "enum".to_string(),
            message: format!("value {instance} not in allowed enum"),
        });
    }

    // String keywords
    if let Some(s) = instance.as_str() {
        let char_len = s.chars().count();
        if let Some(min_len) = obj.get("minLength").and_then(Value::as_u64)
            && (char_len as u64) < min_len
        {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "minLength".to_string(),
                message: format!("string length {char_len} < minLength {min_len}"),
            });
        }
        if let Some(max_len) = obj.get("maxLength").and_then(Value::as_u64)
            && (char_len as u64) > max_len
        {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "maxLength".to_string(),
                message: format!("string length {char_len} > maxLength {max_len}"),
            });
        }
        if let Some(pat) = obj.get("pattern").and_then(Value::as_str) {
            match Regex::new(pat) {
                Ok(re) if !re.is_match(s) => violations.push(SchemaViolation {
                    instance_pointer: pointer.to_owned(),
                    schema_keyword: "pattern".to_string(),
                    message: format!("string did not match pattern /{pat}/"),
                }),
                Err(err) => violations.push(SchemaViolation {
                    instance_pointer: pointer.to_owned(),
                    schema_keyword: "pattern".to_string(),
                    message: format!("invalid regex in schema: {err}"),
                }),
                _ => {}
            }
        }
    }

    // Numeric keywords
    if let Some(num) = instance.as_f64() {
        if let Some(min_v) = obj.get("minimum").and_then(Value::as_f64)
            && num < min_v
        {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "minimum".to_string(),
                message: format!("{num} < minimum {min_v}"),
            });
        }
        if let Some(max_v) = obj.get("maximum").and_then(Value::as_f64)
            && num > max_v
        {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "maximum".to_string(),
                message: format!("{num} > maximum {max_v}"),
            });
        }
        if let Some(ex_min) = obj.get("exclusiveMinimum").and_then(Value::as_f64)
            && num <= ex_min
        {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "exclusiveMinimum".to_string(),
                message: format!("{num} <= exclusiveMinimum {ex_min}"),
            });
        }
        if let Some(ex_max) = obj.get("exclusiveMaximum").and_then(Value::as_f64)
            && num >= ex_max
        {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "exclusiveMaximum".to_string(),
                message: format!("{num} >= exclusiveMaximum {ex_max}"),
            });
        }
    }

    // Array keywords
    if let Some(arr) = instance.as_array() {
        if let Some(min_items) = obj.get("minItems").and_then(Value::as_u64)
            && (arr.len() as u64) < min_items
        {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "minItems".to_string(),
                message: format!("array length {} < minItems {min_items}", arr.len()),
            });
        }
        if let Some(max_items) = obj.get("maxItems").and_then(Value::as_u64)
            && (arr.len() as u64) > max_items
        {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "maxItems".to_string(),
                message: format!("array length {} > maxItems {max_items}", arr.len()),
            });
        }
        if obj.get("uniqueItems").and_then(Value::as_bool) == Some(true) {
            for i in 0..arr.len() {
                if arr[i + 1..].iter().any(|other| other == &arr[i]) {
                    violations.push(SchemaViolation {
                        instance_pointer: pointer.to_owned(),
                        schema_keyword: "uniqueItems".to_string(),
                        message: format!("duplicate item at index {i}"),
                    });
                    break;
                }
            }
        }
        if let Some(item_schema) = obj.get("items") {
            for (idx, item) in arr.iter().enumerate() {
                let child_ptr = format!("{pointer}/{idx}");
                validate_node(root, item_schema, item, &child_ptr, depth + 1, violations);
            }
        }
    }

    // Object keywords
    if let Some(inst_obj) = instance.as_object() {
        if let Some(req_arr) = obj.get("required").and_then(Value::as_array) {
            for req_key in req_arr.iter().filter_map(Value::as_str) {
                if !inst_obj.contains_key(req_key) {
                    violations.push(SchemaViolation {
                        instance_pointer: pointer.to_owned(),
                        schema_keyword: "required".to_string(),
                        message: format!("missing required property `{req_key}`"),
                    });
                }
            }
        }

        let props = obj.get("properties").and_then(Value::as_object);
        let additional = obj.get("additionalProperties");

        for (key, val) in inst_obj {
            let escaped_key = escape_json_pointer(key);
            let child_ptr = format!("{pointer}/{escaped_key}");
            if let Some(prop_schema) = props.and_then(|p| p.get(key)) {
                validate_node(root, prop_schema, val, &child_ptr, depth + 1, violations);
            } else if let Some(add_schema) = additional {
                if add_schema.as_bool() == Some(false) {
                    violations.push(SchemaViolation {
                        instance_pointer: child_ptr,
                        schema_keyword: "additionalProperties".to_string(),
                        message: format!("unexpected property `{key}`"),
                    });
                } else if add_schema.is_object() {
                    validate_node(root, add_schema, val, &child_ptr, depth + 1, violations);
                }
            }
        }
    }

    // Combinators
    if let Some(all_of) = obj.get("allOf").and_then(Value::as_array) {
        for sub in all_of {
            validate_node(root, sub, instance, pointer, depth + 1, violations);
        }
    }
    if let Some(any_of) = obj.get("anyOf").and_then(Value::as_array) {
        let mut any_ok = false;
        for sub in any_of {
            let mut sub_v = Vec::new();
            validate_node(root, sub, instance, pointer, depth + 1, &mut sub_v);
            if sub_v.is_empty() {
                any_ok = true;
                break;
            }
        }
        if !any_ok {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "anyOf".to_string(),
                message: "instance did not match any subschema in `anyOf`".to_string(),
            });
        }
    }
    if let Some(one_of) = obj.get("oneOf").and_then(Value::as_array) {
        let mut matches = 0usize;
        for sub in one_of {
            let mut sub_v = Vec::new();
            validate_node(root, sub, instance, pointer, depth + 1, &mut sub_v);
            if sub_v.is_empty() {
                matches += 1;
            }
        }
        if matches != 1 {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "oneOf".to_string(),
                message: format!("matched {matches} subschemas in `oneOf`, expected exactly 1"),
            });
        }
    }
    if let Some(not_schema) = obj.get("not") {
        let mut sub_v = Vec::new();
        validate_node(root, not_schema, instance, pointer, depth + 1, &mut sub_v);
        if sub_v.is_empty() {
            violations.push(SchemaViolation {
                instance_pointer: pointer.to_owned(),
                schema_keyword: "not".to_string(),
                message: "instance matched forbidden `not` subschema".to_string(),
            });
        }
    }
}

fn matches_type_spec(type_spec: &Value, instance: &Value) -> bool {
    if let Some(t) = type_spec.as_str() {
        matches_single_type(t, instance)
    } else if let Some(arr) = type_spec.as_array() {
        arr.iter()
            .filter_map(Value::as_str)
            .any(|t| matches_single_type(t, instance))
    } else {
        true
    }
}

fn matches_single_type(expected: &str, instance: &Value) -> bool {
    match expected {
        "null" => instance.is_null(),
        "boolean" => instance.is_boolean(),
        "string" => instance.is_string(),
        "number" => instance.is_number(),
        "integer" => {
            instance.is_i64()
                || instance.is_u64()
                || instance
                    .as_f64()
                    .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
        }
        "array" => instance.is_array(),
        "object" => instance.is_object(),
        _ => false,
    }
}

fn json_type_name(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn escape_json_pointer(segment: &str) -> String {
    segment.replace('~', "~0").replace('/', "~1")
}
