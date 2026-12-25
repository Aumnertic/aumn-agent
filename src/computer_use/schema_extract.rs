//! Schema-Guided Declarative Structured Web Extractor.
//!
//! Evaluates declarative [`ExtractionSchema`] specifications against a [`DomArena`], resolving
//! fallback CSS selector chains, extracting text or attribute payloads, applying transformation
//! pipelines (regex capture, trim, price/number coercion, URL resolution), recursing into
//! repeating item lists, and emitting typed `serde_json::Value` records with diagnostics.

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{Map as JsonMap, Number as JsonNumber, Value as JsonValue};

use crate::computer_use::{
    dom::{DomArena, NodeId},
    navigation::resolve_relative_url,
    selectors::DomQuery,
};

/// Target value source on a matched DOM element.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(tag = "kind", content = "arg", rename_all = "snake_case")]
pub enum ValueTarget {
    #[default]
    NormalizedText,
    RawText,
    InnerHtml,
    OuterHtml,
    Attribute(String),
}

/// Post-extraction transformation applied to raw string payloads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", content = "param", rename_all = "snake_case")]
pub enum ValueTransform {
    Trim,
    Lowercase,
    Uppercase,
    StripPrefix(String),
    StripSuffix(String),
    RegexCapture { pattern: String, group: usize },
    ResolveUrl,
}

/// Coerced output type for a schema field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CoercedFieldType {
    #[default]
    String,
    Integer,
    Float,
    Boolean,
}

/// Specification of a single field or nested object/list inside an [`ExtractionSchema`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SchemaFieldSpec {
    pub name: String,
    /// Ordered fallback CSS selectors (first selector returning matches wins).
    pub selectors: Vec<String>,
    #[serde(default)]
    pub target: ValueTarget,
    #[serde(default)]
    pub transforms: Vec<ValueTransform>,
    #[serde(default)]
    pub field_type: CoercedFieldType,
    #[serde(default)]
    pub multiple: bool,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub default_value: Option<JsonValue>,
    /// Optional nested sub-fields evaluated within each matched container element.
    #[serde(default)]
    pub nested_fields: Vec<SchemaFieldSpec>,
}

/// Top-level declarative extraction schema for a page or repeating record collection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExtractionSchema {
    pub schema_name: String,
    /// Optional repeating item container selector (if `Some`, returns a JSON array of records).
    pub root_item_selector: Option<String>,
    pub fields: Vec<SchemaFieldSpec>,
}

/// Diagnostic warning emitted when a required field is missing or coercion fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExtractionDiagnostic {
    pub field_path: String,
    pub message: String,
}

/// Output produced by [`SchemaExtractor::extract`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SchemaExtractionOutput {
    pub schema_name: String,
    pub data: JsonValue,
    pub matched_items: usize,
    pub diagnostics: Vec<ExtractionDiagnostic>,
}

impl SchemaExtractionOutput {
    pub fn is_valid(&self) -> bool {
        self.diagnostics.is_empty()
    }
}

/// Engine evaluating [`ExtractionSchema`] definitions against a [`DomArena`].
#[derive(Debug, Clone, Default)]
pub struct SchemaExtractor;

impl SchemaExtractor {
    pub fn extract(
        arena: &DomArena,
        schema: &ExtractionSchema,
        base_url: Option<&str>,
    ) -> SchemaExtractionOutput {
        let effective_base = base_url.or(arena.base_url.as_deref()).unwrap_or("");
        let mut diagnostics = Vec::new();

        if let Some(item_sel) = &schema.root_item_selector {
            let roots = DomQuery::query_all(arena, item_sel);
            let mut records = Vec::with_capacity(roots.len());
            for (idx, root_id) in roots.into_iter().enumerate() {
                let path_prefix = format!("{}[{idx}]", schema.schema_name);
                let obj = Self::extract_object_at_scope(
                    arena,
                    root_id,
                    &schema.fields,
                    effective_base,
                    &path_prefix,
                    &mut diagnostics,
                );
                records.push(JsonValue::Object(obj));
            }
            let count = records.len();
            SchemaExtractionOutput {
                schema_name: schema.schema_name.clone(),
                data: JsonValue::Array(records),
                matched_items: count,
                diagnostics,
            }
        } else {
            let root = arena.document_root();
            let obj = Self::extract_object_at_scope(
                arena,
                root,
                &schema.fields,
                effective_base,
                &schema.schema_name,
                &mut diagnostics,
            );
            SchemaExtractionOutput {
                schema_name: schema.schema_name.clone(),
                data: JsonValue::Object(obj),
                matched_items: 1,
                diagnostics,
            }
        }
    }

    fn extract_object_at_scope(
        arena: &DomArena,
        scope: NodeId,
        fields: &[SchemaFieldSpec],
        base_url: &str,
        prefix: &str,
        diagnostics: &mut Vec<ExtractionDiagnostic>,
    ) -> JsonMap<String, JsonValue> {
        let mut map = JsonMap::new();
        for spec in fields {
            let field_path = format!("{prefix}.{}", spec.name);
            let val = Self::evaluate_field(arena, scope, spec, base_url, &field_path, diagnostics);
            map.insert(spec.name.clone(), val);
        }
        map
    }

    fn evaluate_field(
        arena: &DomArena,
        scope: NodeId,
        spec: &SchemaFieldSpec,
        base_url: &str,
        field_path: &str,
        diagnostics: &mut Vec<ExtractionDiagnostic>,
    ) -> JsonValue {
        let mut matched_nodes = Vec::new();
        for sel in &spec.selectors {
            let hits = if sel == ":scope" || sel == "." {
                vec![scope]
            } else {
                DomQuery::query_within(arena, scope, sel)
            };
            if !hits.is_empty() {
                matched_nodes = hits;
                break;
            }
        }

        if matched_nodes.is_empty() {
            if let Some(def) = &spec.default_value {
                return def.clone();
            }
            if spec.required {
                diagnostics.push(ExtractionDiagnostic {
                    field_path: field_path.to_owned(),
                    message: format!(
                        "required field matched 0 nodes across selectors {:?}",
                        spec.selectors
                    ),
                });
            }
            return if spec.multiple {
                JsonValue::Array(Vec::new())
            } else {
                JsonValue::Null
            };
        }

        // Nested structured object(s)
        if !spec.nested_fields.is_empty() {
            if spec.multiple {
                let items = matched_nodes
                    .into_iter()
                    .enumerate()
                    .map(|(i, nid)| {
                        let sub_path = format!("{field_path}[{i}]");
                        JsonValue::Object(Self::extract_object_at_scope(
                            arena,
                            nid,
                            &spec.nested_fields,
                            base_url,
                            &sub_path,
                            diagnostics,
                        ))
                    })
                    .collect();
                return JsonValue::Array(items);
            }
            return JsonValue::Object(Self::extract_object_at_scope(
                arena,
                matched_nodes[0],
                &spec.nested_fields,
                base_url,
                field_path,
                diagnostics,
            ));
        }

        if spec.multiple {
            let vals: Vec<JsonValue> = matched_nodes
                .into_iter()
                .filter_map(|nid| {
                    Self::extract_and_coerce_single(
                        arena,
                        nid,
                        spec,
                        base_url,
                        field_path,
                        diagnostics,
                    )
                })
                .collect();
            JsonValue::Array(vals)
        } else {
            Self::extract_and_coerce_single(
                arena,
                matched_nodes[0],
                spec,
                base_url,
                field_path,
                diagnostics,
            )
            .unwrap_or_else(|| spec.default_value.clone().unwrap_or(JsonValue::Null))
        }
    }

    fn extract_and_coerce_single(
        arena: &DomArena,
        node: NodeId,
        spec: &SchemaFieldSpec,
        base_url: &str,
        field_path: &str,
        diagnostics: &mut Vec<ExtractionDiagnostic>,
    ) -> Option<JsonValue> {
        let raw = match &spec.target {
            ValueTarget::NormalizedText => arena.normalized_text(node),
            ValueTarget::RawText => arena.inner_text_raw(node),
            ValueTarget::InnerHtml => arena.inner_html(node),
            ValueTarget::OuterHtml => arena.outer_html(node),
            ValueTarget::Attribute(attr) => arena
                .element(node)?
                .get_attr(attr)
                .map(str::to_owned)?,
        };

        let transformed = apply_transforms(raw, &spec.transforms, base_url);

        match spec.field_type {
            CoercedFieldType::String => Some(JsonValue::String(transformed)),
            CoercedFieldType::Integer => {
                let cleaned = clean_numeric_token(&transformed);
                match cleaned.parse::<i64>() {
                    Ok(n) => Some(JsonValue::Number(JsonNumber::from(n))),
                    Err(_) => {
                        diagnostics.push(ExtractionDiagnostic {
                            field_path: field_path.to_owned(),
                            message: format!("failed to coerce {transformed:?} to integer"),
                        });
                        None
                    }
                }
            }
            CoercedFieldType::Float => {
                let cleaned = clean_numeric_token(&transformed);
                match cleaned.parse::<f64>().ok().and_then(JsonNumber::from_f64) {
                    Some(num) => Some(JsonValue::Number(num)),
                    None => {
                        diagnostics.push(ExtractionDiagnostic {
                            field_path: field_path.to_owned(),
                            message: format!("failed to coerce {transformed:?} to float"),
                        });
                        None
                    }
                }
            }
            CoercedFieldType::Boolean => {
                let b = match transformed.trim().to_ascii_lowercase().as_str() {
                    "true" | "1" | "yes" | "in stock" | "enabled" => true,
                    "false" | "0" | "no" | "out of stock" | "disabled" => false,
                    _ => !transformed.trim().is_empty(),
                };
                Some(JsonValue::Bool(b))
            }
        }
    }
}

fn apply_transforms(mut val: String, transforms: &[ValueTransform], base_url: &str) -> String {
    for tr in transforms {
        match tr {
            ValueTransform::Trim => val = val.trim().to_owned(),
            ValueTransform::Lowercase => val = val.to_ascii_lowercase(),
            ValueTransform::Uppercase => val = val.to_ascii_uppercase(),
            ValueTransform::StripPrefix(p) => {
                if let Some(rest) = val.strip_prefix(p.as_str()) {
                    val = rest.to_owned();
                }
            }
            ValueTransform::StripSuffix(s) => {
                if let Some(rest) = val.strip_suffix(s.as_str()) {
                    val = rest.to_owned();
                }
            }
            ValueTransform::RegexCapture { pattern, group } => {
                if let Ok(re) = Regex::new(pattern) {
                    if let Some(caps) = re.captures(&val) {
                        if let Some(m) = caps.get(*group) {
                            val = m.as_str().to_owned();
                        }
                    }
                }
            }
            ValueTransform::ResolveUrl => {
                if !base_url.is_empty() {
                    val = resolve_relative_url(base_url, &val);
                }
            }
        }
    }
    val
}

fn clean_numeric_token(s: &str) -> String {
    s.trim()
        .trim_start_matches(['$', '€', '£', '¥', '+'])
        .trim_end_matches('%')
        .replace(',', "")
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_typed_records_using_fallback_selectors_and_transforms() {
        let html = r#"
            <div class="catalog">
              <article class="card">
                <h2 class="title"><a href="/p/101">Mechanical Keyboard</a></h2>
                <span class="sale-price">$149.99</span>
                <span class="reviews">(42 reviews)</span>
              </article>
              <article class="card">
                <h2 class="title"><a href="/p/102">USB-C Hub</a></h2>
                <span class="regular-price">$39.50</span>
                <span class="reviews">(18 reviews)</span>
              </article>
            </div>
        "#;
        let schema = ExtractionSchema {
            schema_name: "products".to_owned(),
            root_item_selector: Some("article.card".to_owned()),
            fields: vec![
                SchemaFieldSpec {
                    name: "name".to_owned(),
                    selectors: vec!["h2.title > a".to_owned()],
                    target: ValueTarget::NormalizedText,
                    transforms: vec![],
                    field_type: CoercedFieldType::String,
                    multiple: false,
                    required: true,
                    default_value: None,
                    nested_fields: vec![],
                },
                SchemaFieldSpec {
                    name: "url".to_owned(),
                    selectors: vec!["h2.title > a".to_owned()],
                    target: ValueTarget::Attribute("href".to_owned()),
                    transforms: vec![ValueTransform::ResolveUrl],
                    field_type: CoercedFieldType::String,
                    multiple: false,
                    required: true,
                    default_value: None,
                    nested_fields: vec![],
                },
                SchemaFieldSpec {
                    name: "price".to_owned(),
                    selectors: vec![".sale-price".to_owned(), ".regular-price".to_owned()],
                    target: ValueTarget::NormalizedText,
                    transforms: vec![],
                    field_type: CoercedFieldType::Float,
                    multiple: false,
                    required: true,
                    default_value: None,
                    nested_fields: vec![],
                },
                SchemaFieldSpec {
                    name: "review_count".to_owned(),
                    selectors: vec![".reviews".to_owned()],
                    target: ValueTarget::NormalizedText,
                    transforms: vec![ValueTransform::RegexCapture {
                        pattern: r"\((\d+)\s+reviews\)".to_owned(),
                        group: 1,
                    }],
                    field_type: CoercedFieldType::Integer,
                    multiple: false,
                    required: true,
                    default_value: None,
                    nested_fields: vec![],
                },
            ],
        };

        let dom = DomArena::parse(html);
        let out = SchemaExtractor::extract(&dom, &schema, Some("https://store.example/shop"));
        assert!(out.is_valid());
        assert_eq!(out.matched_items, 2);
        assert_eq!(out.data[0]["price"], serde_json::json!(149.99));
        assert_eq!(out.data[1]["price"], serde_json::json!(39.5));
        assert_eq!(out.data[0]["review_count"], serde_json::json!(42));
        assert_eq!(
            out.data[1]["url"],
            serde_json::json!("https://store.example/p/102")
        );
    }
}
