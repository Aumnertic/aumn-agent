//! Dynamic MCP Tool Catalog, recursive JSON Schema argument/output validator,
//! tool execution context, and built-in Aumn-Agent diagnostic tools.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::RwLock as StdRwLock;
use std::sync::atomic::{AtomicU64, Ordering};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use tokio_util::sync::CancellationToken;

use crate::mcp_hub::protocol::{
    ContentAnnotations, ContentBlock, CursorCodec, JsonRpcError, McpProtocolVersion, RequestId,
    now_epoch_ms, now_rfc3339,
};
use crate::mcp_hub::server::progress_cancel::{
    LoggingLevel, ProgressSender, SessionStructuredLogger,
};
use crate::mcp_hub::server::sampling_broker::SamplingHandle;

/// Behavioral hints attached to an MCP tool descriptor (`ToolAnnotations` in
/// MCP 2025-03-26+).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ToolBehaviorAnnotations {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub destructive_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub idempotent_hint: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_world_hint: Option<bool>,
}

impl ToolBehaviorAnnotations {
    pub fn read_only(title: impl Into<String>) -> Self {
        Self {
            title: Some(title.into()),
            read_only_hint: Some(true),
            destructive_hint: Some(false),
            idempotent_hint: Some(true),
            open_world_hint: Some(false),
        }
    }

    pub fn mutating(title: impl Into<String>, destructive: bool) -> Self {
        Self {
            title: Some(title.into()),
            read_only_hint: Some(false),
            destructive_hint: Some(destructive),
            idempotent_hint: Some(!destructive),
            open_world_hint: Some(false),
        }
    }
}

/// Wire schema descriptor returned inside `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct McpToolSpec {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    pub input_schema: Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_schema: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub annotations: Option<ToolBehaviorAnnotations>,
}

/// Parameters for `tools/list`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ListToolsParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cursor: Option<String>,
}

/// Result payload for `tools/list`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListToolsResult {
    pub tools: Vec<McpToolSpec>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_cursor: Option<String>,
}

/// Parameters for `tools/call`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CallToolParams {
    pub name: String,
    #[serde(default)]
    pub arguments: Option<Map<String, Value>>,
}

/// Result payload for `tools/call` supporting MCP 2025-06-18+ `structuredContent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CallToolResult {
    pub content: Vec<ContentBlock>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub structured_content: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub is_error: Option<bool>,
}

impl CallToolResult {
    pub fn text(text: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::text(text)],
            structured_content: None,
            is_error: None,
        }
    }

    pub fn structured(structured: Value) -> Self {
        let fallback_text =
            serde_json::to_string_pretty(&structured).unwrap_or_else(|_| structured.to_string());
        Self {
            content: vec![ContentBlock::Text {
                text: fallback_text,
                annotations: Some(ContentAnnotations::default()),
            }],
            structured_content: Some(structured),
            is_error: None,
        }
    }

    pub fn tool_error(message: impl Into<String>) -> Self {
        Self {
            content: vec![ContentBlock::text(message)],
            structured_content: None,
            is_error: Some(true),
        }
    }
}

/// Per-invocation runtime context supplied to every `McpToolHandler`.
#[derive(Clone, Debug)]
pub struct ToolExecutionContext {
    pub session_id: String,
    pub request_id: RequestId,
    pub protocol_version: McpProtocolVersion,
    pub cancellation: CancellationToken,
    pub progress: Option<ProgressSender>,
    pub logger: Option<SessionStructuredLogger>,
    pub sampling: Option<SamplingHandle>,
}

impl ToolExecutionContext {
    pub fn report_progress(&self, progress: f64, total: Option<f64>, message: Option<&str>) {
        if let Some(sender) = &self.progress {
            let _ = sender.report(progress, total, message.map(str::to_owned), false);
        }
    }

    pub fn log_info(&self, logger_name: &str, data: Value) {
        if let Some(logger) = &self.logger {
            let _ = logger.emit(LoggingLevel::Info, Some(logger_name), data);
        }
    }
}

/// Async handler trait implemented by native tools exposed over the MCP Server.
#[async_trait]
pub trait McpToolHandler: Send + Sync {
    async fn invoke(
        &self,
        arguments: Value,
        ctx: ToolExecutionContext,
    ) -> Result<CallToolResult, JsonRpcError>;
}

type BoxToolFuture = Pin<Box<dyn Future<Output = Result<CallToolResult, JsonRpcError>> + Send>>;
type ToolClosure =
    dyn Fn(Value, ToolExecutionContext) -> BoxToolFuture + Send + Sync + 'static;

/// Closure adapter implementing `McpToolHandler` for ergonomic registration.
pub struct ClosureToolHandler {
    func: Box<ToolClosure>,
}

impl ClosureToolHandler {
    pub fn new<F, Fut>(func: F) -> Self
    where
        F: Fn(Value, ToolExecutionContext) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<CallToolResult, JsonRpcError>> + Send + 'static,
    {
        Self {
            func: Box::new(move |args, ctx| Box::pin(func(args, ctx))),
        }
    }
}

#[async_trait]
impl McpToolHandler for ClosureToolHandler {
    async fn invoke(
        &self,
        arguments: Value,
        ctx: ToolExecutionContext,
    ) -> Result<CallToolResult, JsonRpcError> {
        (self.func)(arguments, ctx).await
    }
}

/// Validates a JSON value against a Draft-2020-12 subset JSON Schema, returning
/// human-readable field paths for every violation found.
pub fn validate_json_against_schema(
    schema: &Value,
    instance: &Value,
    path: &str,
) -> Result<(), Vec<String>> {
    let mut errors = Vec::new();
    validate_schema_node(schema, instance, path, &mut errors, 0);
    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

fn validate_schema_node(
    schema: &Value,
    instance: &Value,
    path: &str,
    errors: &mut Vec<String>,
    depth: usize,
) {
    if depth > 24 {
        return;
    }
    if let Some(b) = schema.as_bool() {
        if !b {
            errors.push(format!("{path}: value disallowed by `false` schema"));
        }
        return;
    }
    let Some(schema_obj) = schema.as_object() else {
        return;
    };

    if let Some(expected_const) = schema_obj.get("const")
        && instance != expected_const
    {
        errors.push(format!("{path}: must equal constant {expected_const}"));
    }

    if let Some(Value::Array(allowed)) = schema_obj.get("enum")
        && !allowed.iter().any(|candidate| candidate == instance)
    {
        errors.push(format!("{path}: value is not one of allowed enum choices"));
    }

    if let Some(type_spec) = schema_obj.get("type") {
        let matches = match type_spec {
            Value::String(t) => value_matches_json_type(instance, t),
            Value::Array(types) => types
                .iter()
                .filter_map(Value::as_str)
                .any(|t| value_matches_json_type(instance, t)),
            _ => true,
        };
        if !matches {
            errors.push(format!(
                "{path}: expected type {type_spec}, got {}",
                json_type_label(instance)
            ));
            return;
        }
    }

    match instance {
        Value::String(s) => {
            let char_count = s.chars().count();
            if let Some(min_len) = schema_obj.get("minLength").and_then(Value::as_u64)
                && (char_count as u64) < min_len
            {
                errors.push(format!(
                    "{path}: string length {char_count} is less than minLength {min_len}"
                ));
            }
            if let Some(max_len) = schema_obj.get("maxLength").and_then(Value::as_u64)
                && (char_count as u64) > max_len
            {
                errors.push(format!(
                    "{path}: string length {char_count} exceeds maxLength {max_len}"
                ));
            }
        }
        Value::Number(num) => {
            if let Some(val) = num.as_f64() {
                if let Some(min_v) = schema_obj.get("minimum").and_then(Value::as_f64)
                    && val < min_v
                {
                    errors.push(format!("{path}: {val} is less than minimum {min_v}"));
                }
                if let Some(max_v) = schema_obj.get("maximum").and_then(Value::as_f64)
                    && val > max_v
                {
                    errors.push(format!("{path}: {val} exceeds maximum {max_v}"));
                }
            }
        }
        Value::Array(items) => {
            if let Some(min_items) = schema_obj.get("minItems").and_then(Value::as_u64)
                && (items.len() as u64) < min_items
            {
                errors.push(format!(
                    "{path}: array length {} is less than minItems {min_items}",
                    items.len()
                ));
            }
            if let Some(max_items) = schema_obj.get("maxItems").and_then(Value::as_u64)
                && (items.len() as u64) > max_items
            {
                errors.push(format!(
                    "{path}: array length {} exceeds maxItems {max_items}",
                    items.len()
                ));
            }
            if let Some(item_schema) = schema_obj.get("items") {
                for (idx, elem) in items.iter().enumerate() {
                    let child_path = format!("{path}[{idx}]");
                    validate_schema_node(item_schema, elem, &child_path, errors, depth + 1);
                }
            }
        }
        Value::Object(map) => {
            if let Some(Value::Array(req_fields)) = schema_obj.get("required") {
                for req in req_fields.iter().filter_map(Value::as_str) {
                    if !map.contains_key(req) {
                        errors.push(format!("{path}: missing required property `{req}`"));
                    }
                }
            }
            let props = schema_obj.get("properties").and_then(Value::as_object);
            if let Some(props_map) = props {
                for (k, v) in map {
                    if let Some(prop_schema) = props_map.get(k) {
                        let child_path = format!("{path}.{k}");
                        validate_schema_node(prop_schema, v, &child_path, errors, depth + 1);
                    }
                }
            }
            if let Some(additional) = schema_obj.get("additionalProperties") {
                for (k, v) in map {
                    let is_declared = props.is_some_and(|p| p.contains_key(k));
                    if !is_declared {
                        if additional == &Value::Bool(false) {
                            errors.push(format!("{path}: unexpected additional property `{k}`"));
                        } else if additional.is_object() {
                            let child_path = format!("{path}.{k}");
                            validate_schema_node(additional, v, &child_path, errors, depth + 1);
                        }
                    }
                }
            }
        }
        _ => {}
    }
}

fn value_matches_json_type(val: &Value, expected: &str) -> bool {
    match expected {
        "null" => val.is_null(),
        "boolean" => val.is_boolean(),
        "string" => val.is_string(),
        "integer" => val.as_i64().is_some() || val.as_u64().is_some(),
        "number" => val.is_number(),
        "array" => val.is_array(),
        "object" => val.is_object(),
        _ => true,
    }
}

fn json_type_label(val: &Value) -> &'static str {
    match val {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(n) if n.is_i64() || n.is_u64() => "integer",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

struct RegisteredTool {
    spec: McpToolSpec,
    handler: Arc<dyn McpToolHandler>,
}

/// Thread-safe dynamic tool catalog backing `tools/list` and `tools/call`.
#[derive(Clone)]
pub struct ToolsCatalog {
    tools: Arc<StdRwLock<BTreeMap<String, RegisteredTool>>>,
    generation: Arc<AtomicU64>,
    page_size: usize,
}

impl std::fmt::Debug for ToolsCatalog {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ToolsCatalog")
            .field("count", &self.len())
            .field("generation", &self.generation())
            .finish()
    }
}

impl Default for ToolsCatalog {
    fn default() -> Self {
        Self::with_builtins(50)
    }
}

impl ToolsCatalog {
    pub fn empty(page_size: usize) -> Self {
        Self {
            tools: Arc::new(StdRwLock::new(BTreeMap::new())),
            generation: Arc::new(AtomicU64::new(1)),
            page_size: page_size.clamp(1, 500),
        }
    }

    pub fn with_builtins(page_size: usize) -> Self {
        let catalog = Self::empty(page_size);
        catalog.install_builtin_tools();
        catalog
    }

    pub fn len(&self) -> usize {
        self.tools
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Relaxed)
    }

    /// Registers or replaces a tool in the catalog and increments the catalog
    /// generation counter so callers know to emit `notifications/tools/list_changed`.
    pub fn register(
        &self,
        spec: McpToolSpec,
        handler: Arc<dyn McpToolHandler>,
    ) -> Result<bool, JsonRpcError> {
        let name = spec.name.trim();
        if name.is_empty() || name.len() > 128 {
            return Err(JsonRpcError::invalid_params(
                "tool name must be 1..=128 characters",
            ));
        }
        if !spec
            .input_schema
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| t == "object")
        {
            return Err(JsonRpcError::invalid_params(format!(
                "tool `{name}` inputSchema root must have `\"type\": \"object\"`"
            )));
        }
        let replaced = {
            let mut guard = self
                .tools
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard
                .insert(name.to_owned(), RegisteredTool { spec, handler })
                .is_some()
        };
        self.generation.fetch_add(1, Ordering::Relaxed);
        Ok(replaced)
    }

    pub fn unregister(&self, name: &str) -> bool {
        let removed = {
            let mut guard = self
                .tools
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.remove(name).is_some()
        };
        if removed {
            self.generation.fetch_add(1, Ordering::Relaxed);
        }
        removed
    }

    pub fn tool_names(&self) -> Vec<String> {
        self.tools
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .keys()
            .cloned()
            .collect()
    }

    pub fn get_spec(&self, name: &str) -> Option<McpToolSpec> {
        self.tools
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(name)
            .map(|entry| entry.spec.clone())
    }

    pub fn list_paginated(
        &self,
        params: &ListToolsParams,
        codec: &CursorCodec,
        protocol_version: McpProtocolVersion,
    ) -> Result<ListToolsResult, JsonRpcError> {
        let offset = if let Some(raw_cursor) = &params.cursor {
            let (off, _gen) = codec.decode(raw_cursor, "tools/list")?;
            off
        } else {
            0
        };

        let current_gen = self.generation();
        let guard = self
            .tools
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let all_specs: Vec<McpToolSpec> = guard
            .values()
            .skip(offset)
            .take(self.page_size)
            .map(|entry| {
                let mut spec = entry.spec.clone();
                if !protocol_version.supports_structured_tool_output() {
                    spec.output_schema = None;
                }
                spec
            })
            .collect();

        let next_offset = offset + all_specs.len();
        let next_cursor = if next_offset < guard.len() {
            Some(codec.encode("tools/list", next_offset, current_gen))
        } else {
            None
        };

        Ok(ListToolsResult {
            tools: all_specs,
            next_cursor,
        })
    }

    pub async fn call_tool(
        &self,
        params: CallToolParams,
        ctx: ToolExecutionContext,
    ) -> Result<CallToolResult, JsonRpcError> {
        if ctx.cancellation.is_cancelled() {
            return Err(JsonRpcError::cancelled(
                "request cancelled prior to tool dispatch",
            ));
        }

        let (spec, handler) = {
            let guard = self
                .tools
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            let Some(entry) = guard.get(&params.name) else {
                return Err(JsonRpcError::invalid_params(format!(
                    "unknown tool: `{}`",
                    params.name
                )));
            };
            (entry.spec.clone(), Arc::clone(&entry.handler))
        };

        let args_val = Value::Object(params.arguments.unwrap_or_default());
        if let Err(violations) = validate_json_against_schema(&spec.input_schema, &args_val, "$") {
            return Err(
                JsonRpcError::invalid_params(format!(
                    "invalid arguments for tool `{}`: {}",
                    spec.name,
                    violations.join("; ")
                ))
                .with_data(json!({ "violations": violations })),
            );
        }

        let protocol_version = ctx.protocol_version;
        let cancellation = ctx.cancellation.clone();

        let mut result = tokio::select! {
            biased;
            _ = cancellation.cancelled() => {
                return Err(JsonRpcError::cancelled(format!(
                    "tool `{}` cancelled during execution",
                    spec.name
                )));
            }
            res = handler.invoke(args_val, ctx) => res?,
        };

        if let (Some(out_schema), Some(structured)) =
            (&spec.output_schema, &result.structured_content)
            && result.is_error != Some(true)
            && let Err(violations) = validate_json_against_schema(out_schema, structured, "$")
        {
            return Err(JsonRpcError::internal_error(format!(
                "tool `{}` structured output violated outputSchema: {}",
                spec.name,
                violations.join("; ")
            )));
        }

        if !protocol_version.supports_structured_tool_output() {
            result.structured_content = None;
        }
        Ok(result)
    }

    fn install_builtin_tools(&self) {
        let _ = self.register(
            McpToolSpec {
                name: "aumn_server_status".to_owned(),
                title: Some("Aumn MCP Host Status".to_owned()),
                description: Some(
                    "Returns health, timestamp, and active session metadata for the Aumn-Agent MCP Server Host."
                        .to_owned(),
                ),
                input_schema: json!({
                    "type": "object",
                    "properties": {
                        "include_timestamp": { "type": "boolean" }
                    },
                    "additionalProperties": false
                }),
                output_schema: Some(json!({
                    "type": "object",
                    "required": ["status", "session_id", "protocol_version"],
                    "properties": {
                        "status": { "type": "string" },
                        "session_id": { "type": "string" },
                        "protocol_version": { "type": "string" },
                        "timestamp_rfc3339": { "type": "string" },
                        "epoch_ms": { "type": "integer" }
                    }
                })),
                annotations: Some(ToolBehaviorAnnotations::read_only("Aumn MCP Host Status")),
            },
            Arc::new(ClosureToolHandler::new(|args, ctx| async move {
                let include_ts = args
                    .get("include_timestamp")
                    .and_then(Value::as_bool)
                    .unwrap_or(true);
                ctx.report_progress(1.0, Some(1.0), Some("status collected"));
                let mut payload = json!({
                    "status": "healthy",
                    "session_id": ctx.session_id,
                    "protocol_version": ctx.protocol_version.as_str(),
                });
                if include_ts && let Some(obj) = payload.as_object_mut() {
                    obj.insert("timestamp_rfc3339".into(), Value::String(now_rfc3339()));
                    obj.insert("epoch_ms".into(), json!(now_epoch_ms()));
                }
                Ok(CallToolResult::structured(payload))
            })),
        );

        let _ = self.register(
            McpToolSpec {
                name: "aumn_echo_transform".to_owned(),
                title: Some("Text Echo & Transform".to_owned()),
                description: Some(
                    "Echoes input text with optional case conversion and step-by-step MCP progress reporting."
                        .to_owned(),
                ),
                input_schema: json!({
                    "type": "object",
                    "required": ["text"],
                    "properties": {
                        "text": { "type": "string", "minLength": 1, "maxLength": 65536 },
                        "mode": { "type": "string", "enum": ["identity", "uppercase", "lowercase", "reverse_chars"] }
                    },
                    "additionalProperties": false
                }),
                output_schema: None,
                annotations: Some(ToolBehaviorAnnotations::read_only("Text Echo & Transform")),
            },
            Arc::new(ClosureToolHandler::new(|args, ctx| async move {
                let raw = args
                    .get("text")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let mode = args
                    .get("mode")
                    .and_then(Value::as_str)
                    .unwrap_or("identity");
                ctx.report_progress(0.5, Some(1.0), Some("transforming text"));
                let transformed = match mode {
                    "uppercase" => raw.to_uppercase(),
                    "lowercase" => raw.to_lowercase(),
                    "reverse_chars" => raw.chars().rev().collect(),
                    _ => raw.to_owned(),
                };
                ctx.report_progress(1.0, Some(1.0), Some("completed"));
                Ok(CallToolResult::text(transformed))
            })),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn schema_validation_and_structured_tool_execution() {
        let catalog = ToolsCatalog::with_builtins(10);
        let ctx = ToolExecutionContext {
            session_id: "sess-test".into(),
            request_id: RequestId::Number(1),
            protocol_version: McpProtocolVersion::V2026_01_15,
            cancellation: CancellationToken::new(),
            progress: None,
            logger: None,
            sampling: None,
        };

        let invalid_call = CallToolParams {
            name: "aumn_echo_transform".into(),
            arguments: Some(
                serde_json::from_value(json!({ "text": "", "mode": "bad" })).unwrap(),
            ),
        };
        assert!(catalog.call_tool(invalid_call, ctx.clone()).await.is_err());

        let status_call = CallToolParams {
            name: "aumn_server_status".into(),
            arguments: None,
        };
        let res = catalog.call_tool(status_call, ctx).await.unwrap();
        assert!(res.structured_content.is_some());
        assert_eq!(res.structured_content.unwrap()["status"], "healthy");
    }
}
