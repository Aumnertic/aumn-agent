//! Draft-2020-12 JSON Schema AST Compiler & Cycle-Safe Local `$ref` / `$defs` Arena.
//!
//! Compiles raw `serde_json::Value` Draft-2020-12 (and Draft-07 compatible `definitions`)
//! JSON Schemas into an arena-indexed [`CompiledSchema`] graph with pre-compiled regular
//! expressions, enabling allocation-light, cycle-safe recursive validation.

use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::context_engine::{ContextEngineError, Result};

/// Index into [`CompiledSchema::nodes`].
pub type SchemaNodeId = usize;

/// JSON Schema primitive instance type tags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SchemaPrimitiveType {
    Null,
    Boolean,
    Integer,
    Number,
    String,
    Array,
    Object,
}

impl SchemaPrimitiveType {
    /// Parses a JSON Schema `"type"` string literal.
    pub fn from_keyword(s: &str) -> Option<Self> {
        match s {
            "null" => Some(Self::Null),
            "boolean" => Some(Self::Boolean),
            "integer" => Some(Self::Integer),
            "number" => Some(Self::Number),
            "string" => Some(Self::String),
            "array" => Some(Self::Array),
            "object" => Some(Self::Object),
            _ => None,
        }
    }

    /// Checks whether `val` satisfies this JSON Schema primitive type.
    /// Note: in Draft-2020-12, mathematical integers (`1`, `1.0` when integral i64/u64) satisfy both `integer` and `number`.
    pub fn matches_value(self, val: &Value) -> bool {
        match self {
            Self::Null => val.is_null(),
            Self::Boolean => val.is_boolean(),
            Self::Integer => {
                val.is_i64()
                    || val.is_u64()
                    || val
                        .as_f64()
                        .is_some_and(|f| f.is_finite() && f.fract() == 0.0)
            }
            Self::Number => val.is_number(),
            Self::String => val.is_string(),
            Self::Array => val.is_array(),
            Self::Object => val.is_object(),
        }
    }

    /// Canonical Draft-2020-12 keyword label.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Null => "null",
            Self::Boolean => "boolean",
            Self::Integer => "integer",
            Self::Number => "number",
            Self::String => "string",
            Self::Array => "array",
            Self::Object => "object",
        }
    }
}

/// Rule governing unvalidated object properties (`additionalProperties`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdditionalPropertiesRule {
    AllowAll,
    Forbid,
    Schema(SchemaNodeId),
}

/// Pre-compiled Draft-2020-12 schema constraint node stored inside [`CompiledSchema`].
#[derive(Debug, Clone)]
pub struct SchemaNode {
    pub schema_path: String,
    pub boolean_schema: Option<bool>,
    pub ref_target_pointer: Option<String>,
    pub allowed_types: Option<Vec<SchemaPrimitiveType>>,
    pub const_value: Option<Value>,
    pub enum_values: Option<Vec<Value>>,
    pub default_value: Option<Value>,

    // String keywords
    pub min_length: Option<usize>,
    pub max_length: Option<usize>,
    pub pattern: Option<(String, Regex)>,
    pub format: Option<String>,

    // Numeric keywords
    pub minimum: Option<f64>,
    pub maximum: Option<f64>,
    pub exclusive_minimum: Option<f64>,
    pub exclusive_maximum: Option<f64>,
    pub multiple_of: Option<f64>,

    // Array keywords
    pub prefix_items: Vec<SchemaNodeId>,
    pub items_schema: Option<AdditionalPropertiesRule>,
    pub contains_schema: Option<SchemaNodeId>,
    pub min_contains: Option<usize>,
    pub max_contains: Option<usize>,
    pub min_items: Option<usize>,
    pub max_items: Option<usize>,
    pub unique_items: bool,

    // Object keywords
    pub properties: BTreeMap<String, SchemaNodeId>,
    pub pattern_properties: Vec<(String, Regex, SchemaNodeId)>,
    pub additional_properties: AdditionalPropertiesRule,
    pub property_names: Option<SchemaNodeId>,
    pub required: Vec<String>,
    pub dependent_required: BTreeMap<String, Vec<String>>,
    pub dependent_schemas: BTreeMap<String, SchemaNodeId>,
    pub min_properties: Option<usize>,
    pub max_properties: Option<usize>,

    // Logical & conditional composition
    pub all_of: Vec<SchemaNodeId>,
    pub any_of: Vec<SchemaNodeId>,
    pub one_of: Vec<SchemaNodeId>,
    pub not_schema: Option<SchemaNodeId>,
    pub if_schema: Option<SchemaNodeId>,
    pub then_schema: Option<SchemaNodeId>,
    pub else_schema: Option<SchemaNodeId>,
}

impl SchemaNode {
    fn empty(schema_path: String) -> Self {
        Self {
            schema_path,
            boolean_schema: None,
            ref_target_pointer: None,
            allowed_types: None,
            const_value: None,
            enum_values: None,
            default_value: None,
            min_length: None,
            max_length: None,
            pattern: None,
            format: None,
            minimum: None,
            maximum: None,
            exclusive_minimum: None,
            exclusive_maximum: None,
            multiple_of: None,
            prefix_items: Vec::new(),
            items_schema: None,
            contains_schema: None,
            min_contains: None,
            max_contains: None,
            min_items: None,
            max_items: None,
            unique_items: false,
            properties: BTreeMap::new(),
            pattern_properties: Vec::new(),
            additional_properties: AdditionalPropertiesRule::AllowAll,
            property_names: None,
            required: Vec::new(),
            dependent_required: BTreeMap::new(),
            dependent_schemas: BTreeMap::new(),
            min_properties: None,
            max_properties: None,
            all_of: Vec::new(),
            any_of: Vec::new(),
            one_of: Vec::new(),
            not_schema: None,
            if_schema: None,
            then_schema: None,
            else_schema: None,
        }
    }
}

/// Arena-allocated compiled Draft-2020-12 JSON Schema supporting recursive `$ref` definitions.
#[derive(Debug, Clone)]
pub struct CompiledSchema {
    raw_root: Value,
    nodes: Vec<SchemaNode>,
    pointer_to_node: BTreeMap<String, SchemaNodeId>,
    root_id: SchemaNodeId,
}

impl CompiledSchema {
    /// Compiles a Draft-2020-12 (or Draft-07) JSON Schema [`Value`] into a validated arena AST.
    pub fn compile(raw_schema: &Value) -> Result<Self> {
        let mut compiler = SchemaArenaBuilder {
            raw_root: raw_schema.clone(),
            nodes: Vec::new(),
            pointer_to_node: BTreeMap::new(),
            pending_refs: Vec::new(),
        };

        let root_id = compiler.compile_node(raw_schema, "#")?;

        // Eagerly compile `$defs` and `definitions` tables so local `$ref` lookups resolve in O(log N).
        if let Some(obj) = raw_schema.as_object() {
            for defs_key in ["$defs", "definitions"] {
                if let Some(Value::Object(defs_map)) = obj.get(defs_key) {
                    for (name, sub_val) in defs_map {
                        let ptr = format!("#/{defs_key}/{}", escape_json_pointer_token(name));
                        if !compiler.pointer_to_node.contains_key(&ptr) {
                            compiler.compile_node(sub_val, &ptr)?;
                        }
                    }
                }
            }
        }

        // Resolve any `$ref` pointers targeting arbitrary document locations (e.g. `#/properties/foo`).
        let mut idx = 0_usize;
        while idx < compiler.pending_refs.len() {
            let ref_ptr = compiler.pending_refs[idx].clone();
            idx += 1;
            if compiler.pointer_to_node.contains_key(&ref_ptr) {
                continue;
            }
            let json_ptr = ref_ptr.strip_prefix('#').ok_or_else(|| {
                ContextEngineError::SerializationError {
                    reason: format!(
                        "external non-local `$ref` `{ref_ptr}` is not supported in pure offline validator"
                    ),
                }
            })?;
            let target_val = if json_ptr.is_empty() {
                Some(compiler.raw_root.clone())
            } else {
                compiler.raw_root.pointer(json_ptr).cloned()
            };
            let Some(found_val) = target_val else {
                return Err(ContextEngineError::SerializationError {
                    reason: format!("unresolved JSON Schema `$ref` pointer `{ref_ptr}`"),
                });
            };
            compiler.compile_node(&found_val, &ref_ptr)?;
        }

        Ok(Self {
            raw_root: compiler.raw_root,
            nodes: compiler.nodes,
            pointer_to_node: compiler.pointer_to_node,
            root_id,
        })
    }

    /// Root schema node ID.
    pub const fn root_id(&self) -> SchemaNodeId {
        self.root_id
    }

    /// Borrows the raw JSON Schema [`Value`] from which this AST was compiled.
    pub const fn raw_root(&self) -> &Value {
        &self.raw_root
    }

    /// Borrows a compiled [`SchemaNode`] by arena ID.
    pub fn node(&self, id: SchemaNodeId) -> &SchemaNode {
        &self.nodes[id]
    }

    /// Resolves a local `$ref` pointer string (e.g. `"#/$defs/Item"`) to its [`SchemaNodeId`].
    pub fn resolve_ref(&self, ref_ptr: &str) -> Option<SchemaNodeId> {
        self.pointer_to_node.get(ref_ptr).copied()
    }
}

struct SchemaArenaBuilder {
    raw_root: Value,
    nodes: Vec<SchemaNode>,
    pointer_to_node: BTreeMap<String, SchemaNodeId>,
    pending_refs: Vec<String>,
}

impl SchemaArenaBuilder {
    fn compile_node(&mut self, val: &Value, path: &str) -> Result<SchemaNodeId> {
        if let Some(&existing) = self.pointer_to_node.get(path) {
            return Ok(existing);
        }

        let node_id = self.nodes.len();
        self.nodes.push(SchemaNode::empty(path.to_owned()));
        self.pointer_to_node.insert(path.to_owned(), node_id);

        if let Some(b) = val.as_bool() {
            self.nodes[node_id].boolean_schema = Some(b);
            return Ok(node_id);
        }

        let Some(obj) = val.as_object() else {
            return Err(ContextEngineError::SerializationError {
                reason: format!("schema node at `{path}` must be a JSON object or boolean"),
            });
        };

        if let Some(ref_str) = obj.get("$ref").and_then(Value::as_str) {
            let normalized_ref = if ref_str == "#" {
                "#".to_owned()
            } else {
                ref_str.to_owned()
            };
            self.pending_refs.push(normalized_ref.clone());
            self.nodes[node_id].ref_target_pointer = Some(normalized_ref);
        }

        // Parse `type`
        if let Some(type_val) = obj.get("type") {
            let types = parse_type_constraint(type_val, path)?;
            self.nodes[node_id].allowed_types = Some(types);
        }

        if let Some(c) = obj.get("const") {
            self.nodes[node_id].const_value = Some(c.clone());
        }
        if let Some(Value::Array(arr)) = obj.get("enum") {
            self.nodes[node_id].enum_values = Some(arr.clone());
        }
        if let Some(d) = obj.get("default") {
            self.nodes[node_id].default_value = Some(d.clone());
        }

        // String constraints
        self.nodes[node_id].min_length = obj.get("minLength").and_then(Value::as_u64).map(|n| n as usize);
        self.nodes[node_id].max_length = obj.get("maxLength").and_then(Value::as_u64).map(|n| n as usize);
        if let Some(pat_str) = obj.get("pattern").and_then(Value::as_str) {
            let re = Regex::new(pat_str).map_err(|e| ContextEngineError::InvalidPattern {
                pattern: pat_str.to_owned(),
                reason: e.to_string(),
            })?;
            self.nodes[node_id].pattern = Some((pat_str.to_owned(), re));
        }
        if let Some(fmt_str) = obj.get("format").and_then(Value::as_str) {
            self.nodes[node_id].format = Some(fmt_str.to_owned());
        }

        // Numeric constraints
        self.nodes[node_id].minimum = obj.get("minimum").and_then(Value::as_f64);
        self.nodes[node_id].maximum = obj.get("maximum").and_then(Value::as_f64);
        self.nodes[node_id].exclusive_minimum = obj.get("exclusiveMinimum").and_then(Value::as_f64);
        self.nodes[node_id].exclusive_maximum = obj.get("exclusiveMaximum").and_then(Value::as_f64);
        if let Some(m) = obj.get("multipleOf").and_then(Value::as_f64) {
            if m <= 0.0 {
                return Err(ContextEngineError::SerializationError {
                    reason: format!("`multipleOf` at `{path}` must be strictly positive"),
                });
            }
            self.nodes[node_id].multiple_of = Some(m);
        }

        // Array constraints (`prefixItems` + `items` + `contains`)
        if let Some(Value::Array(p_items)) = obj.get("prefixItems") {
            let mut ids = Vec::with_capacity(p_items.len());
            for (idx, sub) in p_items.iter().enumerate() {
                ids.push(self.compile_node(sub, &format!("{path}/prefixItems/{idx}"))?);
            }
            self.nodes[node_id].prefix_items = ids;
        }
        if let Some(items_val) = obj.get("items") {
            let rule = self.compile_additional_rule(items_val, &format!("{path}/items"))?;
            self.nodes[node_id].items_schema = Some(rule);
        }
        if let Some(c_val) = obj.get("contains") {
            let cid = self.compile_node(c_val, &format!("{path}/contains"))?;
            self.nodes[node_id].contains_schema = Some(cid);
        }
        self.nodes[node_id].min_contains = obj.get("minContains").and_then(Value::as_u64).map(|n| n as usize);
        self.nodes[node_id].max_contains = obj.get("maxContains").and_then(Value::as_u64).map(|n| n as usize);
        self.nodes[node_id].min_items = obj.get("minItems").and_then(Value::as_u64).map(|n| n as usize);
        self.nodes[node_id].max_items = obj.get("maxItems").and_then(Value::as_u64).map(|n| n as usize);
        self.nodes[node_id].unique_items = obj.get("uniqueItems").and_then(Value::as_bool).unwrap_or(false);

        // Object constraints
        if let Some(Value::Object(props)) = obj.get("properties") {
            let mut map = BTreeMap::new();
            for (prop_name, sub_val) in props {
                let child_path =
                    format!("{path}/properties/{}", escape_json_pointer_token(prop_name));
                let cid = self.compile_node(sub_val, &child_path)?;
                map.insert(prop_name.clone(), cid);
            }
            self.nodes[node_id].properties = map;
        }
        if let Some(Value::Object(pprops)) = obj.get("patternProperties") {
            let mut list = Vec::with_capacity(pprops.len());
            for (pat_str, sub_val) in pprops {
                let re = Regex::new(pat_str).map_err(|e| ContextEngineError::InvalidPattern {
                    pattern: pat_str.to_owned(),
                    reason: e.to_string(),
                })?;
                let child_path = format!(
                    "{path}/patternProperties/{}",
                    escape_json_pointer_token(pat_str)
                );
                let cid = self.compile_node(sub_val, &child_path)?;
                list.push((pat_str.clone(), re, cid));
            }
            self.nodes[node_id].pattern_properties = list;
        }
        if let Some(add_val) = obj.get("additionalProperties") {
            self.nodes[node_id].additional_properties =
                self.compile_additional_rule(add_val, &format!("{path}/additionalProperties"))?;
        }
        if let Some(pnames) = obj.get("propertyNames") {
            let pid = self.compile_node(pnames, &format!("{path}/propertyNames"))?;
            self.nodes[node_id].property_names = Some(pid);
        }
        if let Some(Value::Array(req_arr)) = obj.get("required") {
            self.nodes[node_id].required = req_arr
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect();
        }
        if let Some(Value::Object(dep_req)) = obj.get("dependentRequired") {
            let mut map = BTreeMap::new();
            for (k, v) in dep_req {
                if let Some(arr) = v.as_array() {
                    let deps = arr
                        .iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect();
                    map.insert(k.clone(), deps);
                }
            }
            self.nodes[node_id].dependent_required = map;
        }
        if let Some(Value::Object(dep_sch)) = obj.get("dependentSchemas") {
            let mut map = BTreeMap::new();
            for (k, sub) in dep_sch {
                let cid = self.compile_node(
                    sub,
                    &format!("{path}/dependentSchemas/{}", escape_json_pointer_token(k)),
                )?;
                map.insert(k.clone(), cid);
            }
            self.nodes[node_id].dependent_schemas = map;
        }
        self.nodes[node_id].min_properties = obj.get("minProperties").and_then(Value::as_u64).map(|n| n as usize);
        self.nodes[node_id].max_properties = obj.get("maxProperties").and_then(Value::as_u64).map(|n| n as usize);

        // Composition & conditionals
        self.nodes[node_id].all_of = self.compile_schema_list(obj.get("allOf"), path, "allOf")?;
        self.nodes[node_id].any_of = self.compile_schema_list(obj.get("anyOf"), path, "anyOf")?;
        self.nodes[node_id].one_of = self.compile_schema_list(obj.get("oneOf"), path, "oneOf")?;
        if let Some(not_val) = obj.get("not") {
            self.nodes[node_id].not_schema =
                Some(self.compile_node(not_val, &format!("{path}/not"))?);
        }
        if let Some(if_val) = obj.get("if") {
            self.nodes[node_id].if_schema =
                Some(self.compile_node(if_val, &format!("{path}/if"))?);
        }
        if let Some(then_val) = obj.get("then") {
            self.nodes[node_id].then_schema =
                Some(self.compile_node(then_val, &format!("{path}/then"))?);
        }
        if let Some(else_val) = obj.get("else") {
            self.nodes[node_id].else_schema =
                Some(self.compile_node(else_val, &format!("{path}/else"))?);
        }

        Ok(node_id)
    }

    fn compile_additional_rule(
        &mut self,
        val: &Value,
        path: &str,
    ) -> Result<AdditionalPropertiesRule> {
        match val.as_bool() {
            Some(true) => Ok(AdditionalPropertiesRule::AllowAll),
            Some(false) => Ok(AdditionalPropertiesRule::Forbid),
            None => Ok(AdditionalPropertiesRule::Schema(
                self.compile_node(val, path)?,
            )),
        }
    }

    fn compile_schema_list(
        &mut self,
        opt_val: Option<&Value>,
        parent_path: &str,
        keyword: &str,
    ) -> Result<Vec<SchemaNodeId>> {
        let Some(Value::Array(arr)) = opt_val else {
            return Ok(Vec::new());
        };
        let mut ids = Vec::with_capacity(arr.len());
        for (idx, item) in arr.iter().enumerate() {
            ids.push(self.compile_node(item, &format!("{parent_path}/{keyword}/{idx}"))?);
        }
        Ok(ids)
    }
}

fn parse_type_constraint(val: &Value, path: &str) -> Result<Vec<SchemaPrimitiveType>> {
    match val {
        Value::String(s) => {
            let t = SchemaPrimitiveType::from_keyword(s).ok_or_else(|| {
                ContextEngineError::SerializationError {
                    reason: format!("unknown JSON Schema `type` `{s}` at `{path}`"),
                }
            })?;
            Ok(vec![t])
        }
        Value::Array(arr) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    ContextEngineError::SerializationError {
                        reason: format!("non-string entry in `type` union array at `{path}`"),
                    }
                })?;
                let t = SchemaPrimitiveType::from_keyword(s).ok_or_else(|| {
                    ContextEngineError::SerializationError {
                        reason: format!("unknown JSON Schema `type` `{s}` at `{path}`"),
                    }
                })?;
                if !out.contains(&t) {
                    out.push(t);
                }
            }
            Ok(out)
        }
        _ => Err(ContextEngineError::SerializationError {
            reason: format!("`type` keyword at `{path}` must be a string or array of strings"),
        }),
    }
}

/// Escapes `~` and `/` in a single RFC 6901 JSON Pointer reference token.
pub fn escape_json_pointer_token(token: &str) -> String {
    if !token.contains('~') && !token.contains('/') {
        return token.to_owned();
    }
    token.replace('~', "~0").replace('/', "~1")
}
