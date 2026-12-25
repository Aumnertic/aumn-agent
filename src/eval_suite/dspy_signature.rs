use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::schema_check::extract_json_payload;
use crate::eval_suite::transcript::TokenUsage;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SignatureFieldType {
    #[default]
    Text,
    Number,
    Boolean,
    JsonObject,
    StringList,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FieldSpec {
    pub name: String,
    pub prefix: String,
    pub description: String,
    pub field_type: SignatureFieldType,
    pub required: bool,
}

impl FieldSpec {
    pub fn new(name: impl Into<String>, description: impl Into<String>) -> Self {
        let name = name.into();
        let prefix = humanize_prefix(&name);
        Self {
            name,
            prefix,
            description: description.into(),
            field_type: SignatureFieldType::Text,
            required: true,
        }
    }

    pub fn with_type(mut self, field_type: SignatureFieldType) -> Self {
        self.field_type = field_type;
        self
    }
}

fn humanize_prefix(ident: &str) -> String {
    let words: Vec<String> = ident
        .split('_')
        .filter(|s| !s.is_empty())
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
                None => String::new(),
            }
        })
        .collect();
    if words.is_empty() {
        ident.to_owned()
    } else {
        words.join(" ")
    }
}

/// DSPy-style declarative typed input/output signature (`"context, question -> reasoning, answer"`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSignature {
    pub name: String,
    pub instructions: String,
    pub inputs: Vec<FieldSpec>,
    pub outputs: Vec<FieldSpec>,
}

impl PromptSignature {
    pub fn new(
        name: impl Into<String>,
        instructions: impl Into<String>,
        inputs: Vec<FieldSpec>,
        outputs: Vec<FieldSpec>,
    ) -> EvalResult<Self> {
        let sig = Self {
            name: name.into(),
            instructions: instructions.into(),
            inputs,
            outputs,
        };
        sig.validate()?;
        Ok(sig)
    }

    /// Parses compact DSPy shorthand such as `"context, question -> reasoning, answer"`.
    pub fn parse_shorthand(
        name: impl Into<String>,
        shorthand: &str,
        instructions: impl Into<String>,
    ) -> EvalResult<Self> {
        let name = name.into();
        let Some((lhs, rhs)) = shorthand.split_once("->") else {
            return Err(EvalSuiteError::Optimizer {
                reason: format!("signature `{shorthand}` missing `->` separator"),
            });
        };
        let parse_side = |side: &str| -> Vec<FieldSpec> {
            side.split(',')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(|raw| {
                    let (field_name, ty) = match raw.split_once(':') {
                        Some((n, t)) => (n.trim(), parse_type_tag(t.trim())),
                        None => (raw, SignatureFieldType::Text),
                    };
                    FieldSpec::new(field_name, format!("{} field", field_name)).with_type(ty)
                })
                .collect()
        };

        Self::new(name, instructions, parse_side(lhs), parse_side(rhs))
    }

    pub fn validate(&self) -> EvalResult<()> {
        if self.inputs.is_empty() || self.outputs.is_empty() {
            return Err(EvalSuiteError::Optimizer {
                reason: format!(
                    "signature `{}` must declare >= 1 input and >= 1 output field",
                    self.name
                ),
            });
        }
        Ok(())
    }

    /// Returns a copy of this signature with an explicit step-by-step `reasoning` field prepended to `outputs`.
    pub fn with_prepended_reasoning(&self) -> Self {
        let mut cloned = self.clone();
        if !cloned.outputs.iter().any(|f| f.name == "reasoning") {
            let mut new_outputs = Vec::with_capacity(cloned.outputs.len() + 1);
            new_outputs.push(FieldSpec::new(
                "reasoning",
                "Step-by-step logical derivation grounded in the provided inputs before producing the final output fields.",
            ));
            new_outputs.extend(cloned.outputs);
            cloned.outputs = new_outputs;
        }
        cloned
    }
}

fn parse_type_tag(tag: &str) -> SignatureFieldType {
    match tag.to_ascii_lowercase().as_str() {
        "number" | "float" | "int" | "f64" | "i64" => SignatureFieldType::Number,
        "bool" | "boolean" => SignatureFieldType::Boolean,
        "json" | "object" => SignatureFieldType::JsonObject,
        "list" | "array" | "vec" => SignatureFieldType::StringList,
        _ => SignatureFieldType::Text,
    }
}

/// Labeled or unlabeled input/output demonstration record for training, validation, and few-shot prompting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptExample {
    pub example_id: String,
    pub inputs: BTreeMap<String, String>,
    #[serde(default)]
    pub labels: BTreeMap<String, String>,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl PromptExample {
    pub fn new(example_id: impl Into<String>) -> Self {
        Self {
            example_id: example_id.into(),
            inputs: BTreeMap::new(),
            labels: BTreeMap::new(),
            tags: Vec::new(),
        }
    }

    pub fn with_input(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.inputs.insert(key.into(), val.into());
        self
    }

    pub fn with_label(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.labels.insert(key.into(), val.into());
        self
    }

    pub fn estimated_tokens(&self) -> usize {
        let chars: usize = self
            .inputs
            .values()
            .chain(self.labels.values())
            .map(String::len)
            .sum();
        (chars / 4).max(8)
    }
}

/// Structured prediction returned by executing a DSPy module on an input mapping.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PromptPrediction {
    pub outputs: BTreeMap<String, String>,
    pub raw_completion: String,
    pub usage: TokenUsage,
    pub latency_ms: f64,
}

impl PromptPrediction {
    pub fn get(&self, field: &str) -> Option<&str> {
        self.outputs.get(field).map(String::as_str)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PromptAdapterKind {
    /// DSPy `[[ ## field ## ]]` section markers (resilient against embedded quotes and code blocks).
    #[default]
    ChatDelimiter,
    /// Strict JSON object rendering and tolerant Markdown-fence JSON parsing.
    JsonStructured,
}

impl PromptAdapterKind {
    pub fn format_prompt(
        self,
        signature: &PromptSignature,
        instruction_override: Option<&str>,
        demos: &[PromptExample],
        inputs: &BTreeMap<String, String>,
    ) -> String {
        let active_instructions = instruction_override.unwrap_or(&signature.instructions);
        match self {
            Self::ChatDelimiter => format_chat_delimiter(signature, active_instructions, demos, inputs),
            Self::JsonStructured => format_json_structured(signature, active_instructions, demos, inputs),
        }
    }

    pub fn parse_completion(
        self,
        signature: &PromptSignature,
        raw_completion: &str,
    ) -> EvalResult<BTreeMap<String, String>> {
        match self {
            Self::ChatDelimiter => parse_chat_delimiter(signature, raw_completion),
            Self::JsonStructured => parse_json_structured(signature, raw_completion),
        }
    }
}

fn format_chat_delimiter(
    sig: &PromptSignature,
    instructions: &str,
    demos: &[PromptExample],
    inputs: &BTreeMap<String, String>,
) -> String {
    let mut buf = String::new();
    buf.push_str("Your input fields are:\n");
    for f in &sig.inputs {
        buf.push_str(&format!("- `{}` ({:?}): {}\n", f.name, f.field_type, f.description));
    }
    buf.push_str("\nYour output fields are:\n");
    for f in &sig.outputs {
        buf.push_str(&format!("- `{}` ({:?}): {}\n", f.name, f.field_type, f.description));
    }
    buf.push_str("\nFormat every field strictly with `[[ ## <field_name> ## ]]` headers.\n");
    buf.push_str("\n### Instructions\n");
    buf.push_str(instructions.trim());
    buf.push_str("\n\n");

    for (idx, demo) in demos.iter().enumerate() {
        buf.push_str(&format!("--- Demonstration {} ---\n", idx + 1));
        for f in &sig.inputs {
            if let Some(val) = demo.inputs.get(&f.name) {
                buf.push_str(&format!("[[ ## {} ## ]]\n{}\n\n", f.name, val.trim()));
            }
        }
        for f in &sig.outputs {
            if let Some(val) = demo.labels.get(&f.name) {
                buf.push_str(&format!("[[ ## {} ## ]]\n{}\n\n", f.name, val.trim()));
            }
        }
    }

    buf.push_str("--- Current Task ---\n");
    for f in &sig.inputs {
        let val = inputs.get(&f.name).map(String::as_str).unwrap_or("");
        buf.push_str(&format!("[[ ## {} ## ]]\n{}\n\n", f.name, val.trim()));
    }
    if let Some(first_out) = sig.outputs.first() {
        buf.push_str(&format!(
            "Respond starting with `[[ ## {} ## ]]` and include all required output fields.\n",
            first_out.name
        ));
    }
    buf
}

fn parse_chat_delimiter(
    sig: &PromptSignature,
    raw: &str,
) -> EvalResult<BTreeMap<String, String>> {
    let mut positions: Vec<(usize, usize, String)> = Vec::new();
    let mut cursor = 0usize;
    while let Some(rel_open) = raw[cursor..].find("[[") {
        let open = cursor + rel_open;
        let after_open = open + 2;
        let Some(rel_close) = raw[after_open..].find("]]") else {
            break;
        };
        let close = after_open + rel_close;
        let inner = raw[after_open..close].trim().trim_matches('#').trim();
        if !inner.is_empty() {
            positions.push((open, close + 2, inner.to_owned()));
        }
        cursor = close + 2;
    }

    let mut extracted = BTreeMap::new();
    for i in 0..positions.len() {
        let (_, content_start, ref name) = positions[i];
        let content_end = positions
            .get(i + 1)
            .map(|(next_open, _, _)| *next_open)
            .unwrap_or(raw.len());
        if name.eq_ignore_ascii_case("completed") {
            continue;
        }
        let val = raw[content_start..content_end].trim().to_owned();
        extracted.insert(name.clone(), val);
    }

    // Fallback for single-output signatures when model answered directly without markers.
    if extracted.is_empty() && sig.outputs.len() == 1 {
        extracted.insert(sig.outputs[0].name.clone(), raw.trim().to_owned());
    }

    for f in &sig.outputs {
        if f.required && !extracted.contains_key(&f.name) {
            return Err(EvalSuiteError::Grader {
                grader: sig.name.clone(),
                code: EvalErrorCode::SchemaValidation,
                reason: format!("completion missing required delimited output field `{}`", f.name),
            });
        }
    }
    Ok(extracted)
}

fn format_json_structured(
    sig: &PromptSignature,
    instructions: &str,
    demos: &[PromptExample],
    inputs: &BTreeMap<String, String>,
) -> String {
    let mut buf = String::new();
    buf.push_str(instructions.trim());
    buf.push_str("\n\nRequired JSON output keys: ");
    let out_names: Vec<&str> = sig.outputs.iter().map(|f| f.name.as_str()).collect();
    buf.push_str(&out_names.join(", "));
    buf.push_str("\n\n");

    for demo in demos {
        buf.push_str("Input: ");
        buf.push_str(&json!(demo.inputs).to_string());
        buf.push_str("\nOutput: ");
        buf.push_str(&json!(demo.labels).to_string());
        buf.push_str("\n\n");
    }
    buf.push_str("Input: ");
    buf.push_str(&json!(inputs).to_string());
    buf.push_str("\nOutput JSON:\n");
    buf
}

fn parse_json_structured(
    sig: &PromptSignature,
    raw: &str,
) -> EvalResult<BTreeMap<String, String>> {
    let slice = extract_json_payload(raw);
    let parsed: Value = serde_json::from_str(slice).map_err(|err| EvalSuiteError::JsonParse {
        context: format!(" in signature `{}` completion", sig.name),
        message: err.to_string(),
    })?;
    let Some(obj) = parsed.as_object() else {
        return Err(EvalSuiteError::JsonParse {
            context: format!(" in signature `{}` completion", sig.name),
            message: "expected JSON object".to_string(),
        });
    };

    let mut out = BTreeMap::new();
    for f in &sig.outputs {
        match obj.get(&f.name) {
            Some(Value::String(s)) => {
                out.insert(f.name.clone(), s.clone());
            }
            Some(other) => {
                out.insert(f.name.clone(), other.to_string());
            }
            None if f.required => {
                return Err(EvalSuiteError::Grader {
                    grader: sig.name.clone(),
                    code: EvalErrorCode::SchemaValidation,
                    reason: format!("JSON output missing required field `{}`", f.name),
                });
            }
            None => {}
        }
    }
    Ok(out)
}
