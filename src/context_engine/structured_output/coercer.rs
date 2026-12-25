//! Schema-Guided Safe Type Coercion & Property Key Normalization Pass.
//!
//! Uses a [`CompiledSchema`] AST to apply high-confidence, reversible normalization fixes
//! to parsed JSON instances before final Draft-2020-12 validation:
//! - Stringified primitives (`"42"` -> `42` for `integer`, `"3.14"` -> `3.14` for `number`,
//!   `"true"` / `"false"` -> `bool`) when string itself is not permitted by `type`.
//! - Single-item array wrapping (`"rust"` -> `["rust"]`) when `array` is expected.
//! - `camelCase` <-> `snake_case` property key remapping (`"userName"` -> `"user_name"`) when an
//!   object lacks a defined schema property and contains an exact normalized spelling match.
//! - Schema `"default"` injection for omitted optional properties.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Number, Value};

use super::schema_ast::{
    AdditionalPropertiesRule, CompiledSchema, SchemaNodeId, SchemaPrimitiveType,
    escape_json_pointer_token,
};

/// Single schema-guided coercion applied to an instance node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoercionAction {
    StringToInteger { pointer: String },
    StringToNumber { pointer: String },
    StringToBoolean { pointer: String },
    WrappedScalarIntoSingleElementArray { pointer: String },
    NormalizedPropertyKeyCase { pointer: String, from: String, to: String },
    NormalizedEnumCase { pointer: String, from: String, to: String },
    InjectedSchemaDefault { pointer: String },
}

/// Configuration flags toggling allowed coercion rules.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoercerConfig {
    pub coerce_stringified_primitives: bool,
    pub wrap_scalar_into_array: bool,
    pub normalize_property_key_casing: bool,
    pub normalize_case_insensitive_enums: bool,
    pub inject_missing_defaults: bool,
}

impl Default for CoercerConfig {
    fn default() -> Self {
        Self {
            coerce_stringified_primitives: true,
            wrap_scalar_into_array: true,
            normalize_property_key_casing: true,
            normalize_case_insensitive_enums: true,
            inject_missing_defaults: true,
        }
    }
}

/// Schema-guided normalizer bridging minor LLM serialization quirks prior to strict validation.
#[derive(Debug, Clone, Default)]
pub struct SchemaGuidedCoercer {
    config: CoercerConfig,
}

impl SchemaGuidedCoercer {
    /// Creates a [`SchemaGuidedCoercer`] with the specified configuration.
    pub const fn new(config: CoercerConfig) -> Self {
        Self { config }
    }

    /// Mutates `instance` in-place guided by `schema`, returning all [`CoercionAction`]s performed.
    pub fn coerce(&self, schema: &CompiledSchema, instance: &mut Value) -> Vec<CoercionAction> {
        let mut actions = Vec::new();
        self.coerce_node(schema, schema.root_id(), instance, "", 0, &mut actions);
        actions
    }

    fn coerce_node(
        &self,
        schema: &CompiledSchema,
        node_id: SchemaNodeId,
        instance: &mut Value,
        ptr: &str,
        depth: usize,
        actions: &mut Vec<CoercionAction>,
    ) {
        if depth > 48 {
            return;
        }
        let node = schema.node(node_id);

        if let Some(ref target_ptr) = node.ref_target_pointer {
            if let Some(target_id) = schema.resolve_ref(target_ptr) {
                self.coerce_node(schema, target_id, instance, ptr, depth + 1, actions);
            }
        }

        // 1. Stringified primitive coercion when `string` is NOT in `allowed_types`
        if self.config.coerce_stringified_primitives {
            if let (Some(allowed), Some(raw_s)) =
                (&node.allowed_types, instance.as_str().map(str::to_owned))
            {
                let allows_str = allowed.contains(&SchemaPrimitiveType::String);
                if !allows_str {
                    let trimmed = raw_s.trim();
                    if allowed.contains(&SchemaPrimitiveType::Integer) {
                        if let Ok(iv) = trimmed.parse::<i64>() {
                            *instance = Value::Number(Number::from(iv));
                            actions.push(CoercionAction::StringToInteger {
                                pointer: ptr.to_owned(),
                            });
                        }
                    } else if allowed.contains(&SchemaPrimitiveType::Number) {
                        if let Ok(fv) = trimmed.parse::<f64>() {
                            if let Some(num) = Number::from_f64(fv) {
                                *instance = Value::Number(num);
                                actions.push(CoercionAction::StringToNumber {
                                    pointer: ptr.to_owned(),
                                });
                            }
                        }
                    } else if allowed.contains(&SchemaPrimitiveType::Boolean) {
                        if trimmed.eq_ignore_ascii_case("true") {
                            *instance = Value::Bool(true);
                            actions.push(CoercionAction::StringToBoolean {
                                pointer: ptr.to_owned(),
                            });
                        } else if trimmed.eq_ignore_ascii_case("false") {
                            *instance = Value::Bool(false);
                            actions.push(CoercionAction::StringToBoolean {
                                pointer: ptr.to_owned(),
                            });
                        }
                    }
                }
            }
        }

        // 2. Case-insensitive string enum snap (`"HIGH"` -> `"high"`)
        if self.config.normalize_case_insensitive_enums {
            if let (Some(enums), Some(cur_s)) =
                (&node.enum_values, instance.as_str().map(str::to_owned))
            {
                let exact_match = enums.iter().any(|e| e.as_str() == Some(cur_s.as_str()));
                if !exact_match {
                    let ci_matches: Vec<&str> = enums
                        .iter()
                        .filter_map(Value::as_str)
                        .filter(|e| e.eq_ignore_ascii_case(&cur_s))
                        .collect();
                    if ci_matches.len() == 1 {
                        let canonical = ci_matches[0].to_owned();
                        *instance = Value::String(canonical.clone());
                        actions.push(CoercionAction::NormalizedEnumCase {
                            pointer: ptr.to_owned(),
                            from: cur_s,
                            to: canonical,
                        });
                    }
                }
            }
        }

        // 3. Single scalar/object wrapped into 1-element array when `allowed_types == [Array]`
        if self.config.wrap_scalar_into_array {
            if let Some(ref allowed) = node.allowed_types {
                if allowed.as_slice() == [SchemaPrimitiveType::Array]
                    && !instance.is_array()
                    && !instance.is_null()
                {
                    let inner = instance.take();
                    *instance = Value::Array(vec![inner]);
                    actions.push(CoercionAction::WrappedScalarIntoSingleElementArray {
                        pointer: ptr.to_owned(),
                    });
                }
            }
        }

        // 4. Recurse into arrays
        if let Some(arr) = instance.as_array_mut() {
            for (idx, elem) in arr.iter_mut().enumerate() {
                let elem_ptr = format!("{ptr}/{idx}");
                if let Some(&prefix_id) = node.prefix_items.get(idx) {
                    self.coerce_node(schema, prefix_id, elem, &elem_ptr, depth + 1, actions);
                } else if let Some(AdditionalPropertiesRule::Schema(item_id)) = node.items_schema {
                    self.coerce_node(schema, item_id, elem, &elem_ptr, depth + 1, actions);
                }
            }
        }

        // 5. Object key case normalization, default injection & property recursion
        if let Some(map) = instance.as_object_mut() {
            if self.config.normalize_property_key_casing && !node.properties.is_empty() {
                normalize_object_keys(map, &node.properties, ptr, actions);
            }

            if self.config.inject_missing_defaults {
                for (prop_name, &prop_node_id) in &node.properties {
                    if !map.contains_key(prop_name) {
                        if let Some(ref def_val) = schema.node(prop_node_id).default_value {
                            map.insert(prop_name.clone(), def_val.clone());
                            actions.push(CoercionAction::InjectedSchemaDefault {
                                pointer: format!(
                                    "{ptr}/{}",
                                    escape_json_pointer_token(prop_name)
                                ),
                            });
                        }
                    }
                }
            }

            for (k, v) in map.iter_mut() {
                let child_ptr = format!("{ptr}/{}", escape_json_pointer_token(k));
                if let Some(&prop_id) = node.properties.get(k) {
                    self.coerce_node(schema, prop_id, v, &child_ptr, depth + 1, actions);
                } else if let AdditionalPropertiesRule::Schema(add_id) = node.additional_properties
                {
                    self.coerce_node(schema, add_id, v, &child_ptr, depth + 1, actions);
                }
            }
        }
    }
}

fn normalize_object_keys(
    map: &mut Map<String, Value>,
    schema_props: &std::collections::BTreeMap<String, SchemaNodeId>,
    parent_ptr: &str,
    actions: &mut Vec<CoercionAction>,
) {
    let missing_schema_keys: Vec<(String, String)> = schema_props
        .keys()
        .filter(|sk| !map.contains_key(*sk))
        .map(|sk| (sk.clone(), canonical_alnum_key(sk)))
        .collect();

    if missing_schema_keys.is_empty() {
        return;
    }

    let unknown_instance_keys: Vec<String> = map
        .keys()
        .filter(|ik| !schema_props.contains_key(*ik))
        .cloned()
        .collect();

    for inst_k in unknown_instance_keys {
        let norm_inst = canonical_alnum_key(&inst_k);
        let matches: Vec<&String> = missing_schema_keys
            .iter()
            .filter(|(_, norm_sk)| *norm_sk == norm_inst)
            .map(|(sk, _)| sk)
            .collect();
        if matches.len() == 1 {
            let target_key = matches[0].clone();
            if !map.contains_key(&target_key) {
                if let Some(val) = map.remove(&inst_k) {
                    map.insert(target_key.clone(), val);
                    actions.push(CoercionAction::NormalizedPropertyKeyCase {
                        pointer: format!("{parent_ptr}/{}", escape_json_pointer_token(&target_key)),
                        from: inst_k,
                        to: target_key,
                    });
                }
            }
        }
    }
}

fn canonical_alnum_key(s: &str) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .map(|c| c.to_ascii_lowercase())
        .collect()
}
