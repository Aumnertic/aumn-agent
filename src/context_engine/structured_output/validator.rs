//! Draft-2020-12 Pure-Rust JSON Schema Validator.
//!
//! Evaluates arbitrary `serde_json::Value` instances against a pre-compiled [`CompiledSchema`],
//! collecting all constraint violations with exact RFC 6901 instance JSON Pointer paths,
//! schema keyword paths, offending value previews, and machine-actionable fix hints.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_engine::artifact_outline::truncate_utf8_chars;

use super::format_checkers::validate_string_format;
use super::schema_ast::{
    AdditionalPropertiesRule, CompiledSchema, SchemaNode, SchemaNodeId, escape_json_pointer_token,
};

/// Single Draft-2020-12 validation error discovered on an instance node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationViolation {
    /// RFC 6901 JSON Pointer into the validated JSON instance (e.g. `"/users/0/email"` or `""` at root).
    pub instance_pointer: String,
    /// JSON Schema keyword path that rejected the value (e.g. `"#/properties/email/format"`).
    pub schema_path: String,
    /// Violated Draft-2020-12 keyword name (`"type"`, `"required"`, `"pattern"`, `"oneOf"`, etc.).
    pub keyword: String,
    /// Concise human- and LLM-readable description of the expected constraint.
    pub expected: String,
    /// Compact preview of the offending actual value.
    pub actual_preview: String,
    /// Concrete remediation hint suitable for self-correction feedback prompts.
    pub fix_hint: String,
}

/// Complete outcome of validating a JSON value against a [`CompiledSchema`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ValidationReport {
    pub is_valid: bool,
    pub violations: Vec<ValidationViolation>,
}

impl ValidationReport {
    /// Deterministic key summarizing the distinct `(instance_pointer, keyword)` failure signature
    /// used by [`super::feedback_loop::ValidationFeedbackLoop`] to detect stuck retry loops.
    pub fn failure_signature(&self) -> String {
        let mut parts: Vec<String> = self
            .violations
            .iter()
            .map(|v| format!("{}@{}", v.keyword, v.instance_pointer))
            .collect();
        parts.sort();
        parts.dedup();
        parts.join("|")
    }
}

/// Configurable pure-Rust Draft-2020-12 JSON Schema validator.
#[derive(Debug, Clone)]
pub struct JsonSchemaValidator {
    max_recursion_depth: usize,
    max_collected_violations: usize,
}

impl Default for JsonSchemaValidator {
    fn default() -> Self {
        Self {
            max_recursion_depth: 64,
            max_collected_violations: 64,
        }
    }
}

impl JsonSchemaValidator {
    /// Creates a validator with custom recursion and violation collection caps.
    pub const fn new(max_recursion_depth: usize, max_collected_violations: usize) -> Self {
        Self {
            max_recursion_depth,
            max_collected_violations,
        }
    }

    /// Validates `instance` against `schema` starting at the root node (`""`).
    pub fn validate(&self, schema: &CompiledSchema, instance: &Value) -> ValidationReport {
        let mut violations = Vec::new();
        self.validate_node(schema, schema.root_id(), instance, "", 0, &mut violations);
        ValidationReport {
            is_valid: violations.is_empty(),
            violations,
        }
    }

    fn matches_silently(
        &self,
        schema: &CompiledSchema,
        node_id: SchemaNodeId,
        instance: &Value,
        depth: usize,
    ) -> bool {
        let mut scratch = Vec::new();
        self.validate_node(schema, node_id, instance, "", depth + 1, &mut scratch);
        scratch.is_empty()
    }

    fn validate_node(
        &self,
        schema: &CompiledSchema,
        node_id: SchemaNodeId,
        instance: &Value,
        ptr: &str,
        depth: usize,
        out: &mut Vec<ValidationViolation>,
    ) {
        if out.len() >= self.max_collected_violations || depth > self.max_recursion_depth {
            return;
        }
        let node = schema.node(node_id);

        if let Some(allow) = node.boolean_schema {
            if !allow {
                record_violation(
                    out,
                    ptr,
                    &node.schema_path,
                    "false_schema",
                    "no value permitted (`false` schema)".to_owned(),
                    instance,
                    "Remove this disallowed property or element.".to_owned(),
                );
            }
            return;
        }

        if let Some(ref target_ptr) = node.ref_target_pointer {
            if let Some(target_id) = schema.resolve_ref(target_ptr) {
                self.validate_node(schema, target_id, instance, ptr, depth + 1, out);
            }
        }

        if let Some(ref allowed) = node.allowed_types {
            if !allowed.iter().any(|t| t.matches_value(instance)) {
                let list: Vec<&str> = allowed.iter().map(|t| t.as_str()).collect();
                record_violation(
                    out,
                    ptr,
                    &node.schema_path,
                    "type",
                    format!("type in [{}]", list.join(", ")),
                    instance,
                    format!("Provide a JSON value of type {}.", list.join(" or ")),
                );
                return;
            }
        }

        self.check_scalar_keywords(node, instance, ptr, out);
        self.check_array_keywords(schema, node, instance, ptr, depth, out);
        self.check_object_keywords(schema, node, instance, ptr, depth, out);
        self.check_composition_keywords(schema, node, instance, ptr, depth, out);
    }

    fn check_scalar_keywords(
        &self,
        node: &SchemaNode,
        instance: &Value,
        ptr: &str,
        out: &mut Vec<ValidationViolation>,
    ) {
        let base = &node.schema_path;
        if let Some(ref c_val) = node.const_value {
            if !json_numeric_aware_eq(instance, c_val) {
                let c = compact_val(c_val);
                record_violation(out, ptr, base, "const", format!("exact constant {c}"), instance, format!("Set value exactly to {c}."));
            }
        }
        if let Some(ref enums) = node.enum_values {
            if !enums.iter().any(|e| json_numeric_aware_eq(instance, e)) {
                let list = enums.iter().take(10).map(compact_val).collect::<Vec<_>>().join(", ");
                record_violation(out, ptr, base, "enum", format!("one of [{list}]"), instance, format!("Choose one of [{list}]."));
            }
        }

        if let Some(s) = instance.as_str() {
            let char_len = s.chars().count();
            if let Some(min_l) = node.min_length.filter(|&m| char_len < m) {
                record_violation(out, ptr, base, "minLength", format!("length >= {min_l} chars (got {char_len})"), instance, format!("Provide at least {min_l} characters."));
            }
            if let Some(max_l) = node.max_length.filter(|&m| char_len > m) {
                record_violation(out, ptr, base, "maxLength", format!("length <= {max_l} chars (got {char_len})"), instance, format!("Shorten string to <= {max_l} characters."));
            }
            if let Some((ref pat_str, ref re)) = node.pattern {
                if !re.is_match(s) {
                    record_violation(out, ptr, base, "pattern", format!("matches regex `{pat_str}`"), instance, format!("Format string to match `{pat_str}`."));
                }
            }
            if let Some(ref fmt_name) = node.format {
                if let Err(reason) = validate_string_format(fmt_name, s) {
                    record_violation(out, ptr, base, "format", format!("valid `{fmt_name}` ({reason})"), instance, format!("Format string as valid `{fmt_name}`."));
                }
            }
        }

        if let Some(num) = instance.as_f64() {
            if let Some(min_v) = node.minimum.filter(|&m| num < m) {
                record_violation(out, ptr, base, "minimum", format!("number >= {min_v}"), instance, format!("Use value >= {min_v}."));
            }
            if let Some(max_v) = node.maximum.filter(|&m| num > m) {
                record_violation(out, ptr, base, "maximum", format!("number <= {max_v}"), instance, format!("Use value <= {max_v}."));
            }
            if let Some(ex_min) = node.exclusive_minimum.filter(|&m| num <= m) {
                record_violation(out, ptr, base, "exclusiveMinimum", format!("number > {ex_min}"), instance, format!("Use value > {ex_min}."));
            }
            if let Some(ex_max) = node.exclusive_maximum.filter(|&m| num >= m) {
                record_violation(out, ptr, base, "exclusiveMaximum", format!("number < {ex_max}"), instance, format!("Use value < {ex_max}."));
            }
            if let Some(mult) = node.multiple_of {
                let q = num / mult;
                if (q - q.round()).abs() > 1e-9 {
                    record_violation(out, ptr, base, "multipleOf", format!("multiple of {mult}"), instance, format!("Adjust value to a multiple of {mult}."));
                }
            }
        }
    }

    fn check_array_keywords(
        &self,
        schema: &CompiledSchema,
        node: &SchemaNode,
        instance: &Value,
        ptr: &str,
        depth: usize,
        out: &mut Vec<ValidationViolation>,
    ) {
        let Some(arr) = instance.as_array() else {
            return;
        };
        let base = &node.schema_path;
        if let Some(min_i) = node.min_items.filter(|&m| arr.len() < m) {
            record_violation(out, ptr, base, "minItems", format!("array len >= {min_i} (got {})", arr.len()), instance, format!("Include at least {min_i} items."));
        }
        if let Some(max_i) = node.max_items.filter(|&m| arr.len() > m) {
            record_violation(out, ptr, base, "maxItems", format!("array len <= {max_i} (got {})", arr.len()), instance, format!("Trim array to <= {max_i} items."));
        }
        if node.unique_items {
            for i in 0..arr.len() {
                if arr[i + 1..].iter().any(|o| json_numeric_aware_eq(&arr[i], o)) {
                    record_violation(out, ptr, base, "uniqueItems", "all elements distinct".to_owned(), &arr[i], "Remove duplicate array elements.".to_owned());
                    break;
                }
            }
        }

        for (idx, elem) in arr.iter().enumerate() {
            let elem_ptr = format!("{ptr}/{idx}");
            if let Some(&prefix_id) = node.prefix_items.get(idx) {
                self.validate_node(schema, prefix_id, elem, &elem_ptr, depth + 1, out);
            } else if let Some(rule) = node.items_schema {
                match rule {
                    AdditionalPropertiesRule::AllowAll => {}
                    AdditionalPropertiesRule::Forbid => {
                        record_violation(out, &elem_ptr, base, "items", format!("no items beyond {} prefixItems", node.prefix_items.len()), elem, "Remove extra tuple items.".to_owned());
                    }
                    AdditionalPropertiesRule::Schema(item_id) => {
                        self.validate_node(schema, item_id, elem, &elem_ptr, depth + 1, out);
                    }
                }
            }
        }

        if let Some(contains_id) = node.contains_schema {
            let count = arr.iter().filter(|e| self.matches_silently(schema, contains_id, e, depth)).count();
            let min_c = node.min_contains.unwrap_or(1);
            if count < min_c {
                record_violation(out, ptr, base, "contains", format!(">= {min_c} matching item(s) (found {count})"), instance, "Include required `contains` element.".to_owned());
            }
            if let Some(max_c) = node.max_contains.filter(|&m| count > m) {
                record_violation(out, ptr, base, "maxContains", format!("<= {max_c} matching item(s) (found {count})"), instance, "Reduce `contains` matches.".to_owned());
            }
        }
    }

    fn check_object_keywords(
        &self,
        schema: &CompiledSchema,
        node: &SchemaNode,
        instance: &Value,
        ptr: &str,
        depth: usize,
        out: &mut Vec<ValidationViolation>,
    ) {
        let Some(map) = instance.as_object() else {
            return;
        };
        let base = &node.schema_path;
        if let Some(min_p) = node.min_properties.filter(|&m| map.len() < m) {
            record_violation(out, ptr, base, "minProperties", format!(">= {min_p} properties (got {})", map.len()), instance, format!("Provide >= {min_p} properties."));
        }
        if let Some(max_p) = node.max_properties.filter(|&m| map.len() > m) {
            record_violation(out, ptr, base, "maxProperties", format!("<= {max_p} properties (got {})", map.len()), instance, format!("Keep <= {max_p} properties."));
        }

        for req_key in &node.required {
            if !map.contains_key(req_key) {
                record_violation(out, ptr, base, "required", format!("required key `{req_key}` present"), instance, format!("Add required field `\"{req_key}\"`."));
            }
        }
        for (trigger_key, dep_keys) in &node.dependent_required {
            if map.contains_key(trigger_key) {
                for dk in dep_keys.iter().filter(|k| !map.contains_key(*k)) {
                    record_violation(out, ptr, base, "dependentRequired", format!("`{dk}` required when `{trigger_key}` present"), instance, format!("Add `{dk}` or omit `{trigger_key}`."));
                }
            }
        }
        for (trigger_key, &dep_node_id) in &node.dependent_schemas {
            if map.contains_key(trigger_key) {
                self.validate_node(schema, dep_node_id, instance, ptr, depth + 1, out);
            }
        }

        for (key, val) in map {
            let child_ptr = format!("{ptr}/{}", escape_json_pointer_token(key));
            if let Some(pname_id) = node.property_names {
                self.validate_node(schema, pname_id, &Value::String(key.clone()), &child_ptr, depth + 1, out);
            }

            let mut matched = false;
            if let Some(&prop_id) = node.properties.get(key) {
                matched = true;
                self.validate_node(schema, prop_id, val, &child_ptr, depth + 1, out);
            }
            for (_, re, pat_id) in &node.pattern_properties {
                if re.is_match(key) {
                    matched = true;
                    self.validate_node(schema, *pat_id, val, &child_ptr, depth + 1, out);
                }
            }

            if !matched {
                match node.additional_properties {
                    AdditionalPropertiesRule::AllowAll => {}
                    AdditionalPropertiesRule::Forbid => {
                        let valid: Vec<&str> = node.properties.keys().map(String::as_str).collect();
                        record_violation(out, &child_ptr, base, "additionalProperties", format!("unknown key `{key}` forbidden (allowed: [{}])", valid.join(", ")), val, format!("Remove unknown key `\"{key}\"`."));
                    }
                    AdditionalPropertiesRule::Schema(add_id) => {
                        self.validate_node(schema, add_id, val, &child_ptr, depth + 1, out);
                    }
                }
            }
        }
    }

    fn check_composition_keywords(
        &self,
        schema: &CompiledSchema,
        node: &SchemaNode,
        instance: &Value,
        ptr: &str,
        depth: usize,
        out: &mut Vec<ValidationViolation>,
    ) {
        let base = &node.schema_path;
        for &sub_id in &node.all_of {
            self.validate_node(schema, sub_id, instance, ptr, depth + 1, out);
        }
        if !node.any_of.is_empty() && !node.any_of.iter().any(|&sid| self.matches_silently(schema, sid, instance, depth)) {
            record_violation(out, ptr, base, "anyOf", format!("matches >= 1 of {} `anyOf` branches", node.any_of.len()), instance, "Conform value to at least one `anyOf` branch.".to_owned());
        }
        if !node.one_of.is_empty() {
            let passed = node.one_of.iter().filter(|&&sid| self.matches_silently(schema, sid, instance, depth)).count();
            if passed != 1 {
                record_violation(out, ptr, base, "oneOf", format!("matches exactly 1 `oneOf` branch (matched {passed})"), instance, "Ensure value matches exactly one `oneOf` variant.".to_owned());
            }
        }
        if let Some(not_id) = node.not_schema {
            if self.matches_silently(schema, not_id, instance, depth) {
                record_violation(out, ptr, base, "not", "must NOT match `not` subschema".to_owned(), instance, "Change value so it violates the `not` subschema.".to_owned());
            }
        }
        if let Some(if_id) = node.if_schema {
            if self.matches_silently(schema, if_id, instance, depth) {
                if let Some(then_id) = node.then_schema {
                    self.validate_node(schema, then_id, instance, ptr, depth + 1, out);
                }
            } else if let Some(else_id) = node.else_schema {
                self.validate_node(schema, else_id, instance, ptr, depth + 1, out);
            }
        }
    }
}

fn record_violation(
    out: &mut Vec<ValidationViolation>,
    ptr: &str,
    base_schema_path: &str,
    keyword: &str,
    expected: String,
    actual: &Value,
    fix_hint: String,
) {
    out.push(ValidationViolation {
        instance_pointer: ptr.to_owned(),
        schema_path: format!("{base_schema_path}/{keyword}"),
        keyword: keyword.to_owned(),
        expected,
        actual_preview: compact_val(actual),
        fix_hint,
    });
}

fn compact_val(v: &Value) -> String {
    let s = serde_json::to_string(v).unwrap_or_else(|_| "null".to_owned());
    truncate_utf8_chars(&s, 96)
}

fn json_numeric_aware_eq(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(na), Value::Number(nb)) => na
            .as_f64()
            .zip(nb.as_f64())
            .is_some_and(|(fa, fb)| (fa - fb).abs() <= 1e-12),
        (Value::Array(aa), Value::Array(ab)) => {
            aa.len() == ab.len() && aa.iter().zip(ab.iter()).all(|(x, y)| json_numeric_aware_eq(x, y))
        }
        (Value::Object(oa), Value::Object(ob)) => {
            oa.len() == ob.len()
                && oa
                    .iter()
                    .all(|(k, va)| ob.get(k).is_some_and(|vb| json_numeric_aware_eq(va, vb)))
        }
        _ => a == b,
    }
}
