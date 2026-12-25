//! Provider-Specific Wire Payload Serializer for KV-Cache-Aligned Requests.
//!
//! Renders canonicalized system instructions, sorted tool JSON Schemas, pinned workspace
//! context, conversation turns, and [`BreakpointPlan`] annotations into provider-ready
//! wire payloads for Anthropic, OpenAI, Google Gemini, and DeepSeek APIs.

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::cache_breakpoints::BreakpointPlan;
use super::types::{
    CacheControlDirective, ContentPart, ContextMessage, ContextRole, ProviderFamily, ToolSchemaSpec,
};

/// Anthropic Messages API wire structure with explicit `cache_control` block markers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AnthropicWirePayload {
    pub model: String,
    pub system: Vec<Value>,
    pub tools: Vec<Value>,
    pub messages: Vec<Value>,
    pub explicit_breakpoint_count: usize,
}

/// OpenAI Chat Completions / Responses compatible wire structure with `prompt_cache_key`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OpenAiWirePayload {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prompt_cache_key: Option<String>,
    pub tools: Vec<Value>,
    pub messages: Vec<Value>,
}

/// Google Gemini wire structure supporting optional `CachedContent` prefix extraction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct GeminiWirePayload {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_content_request: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub system_instruction: Option<Value>,
    pub tools: Vec<Value>,
    pub contents: Vec<Value>,
}

/// DeepSeek Chat / Reasoner wire structure stripping historical `Thinking` blocks for KV continuity.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeepSeekWirePayload {
    pub model: String,
    pub tools: Vec<Value>,
    pub messages: Vec<Value>,
    pub stripped_historical_thinking_blocks: usize,
}

/// Unified enum wrapping the target provider's serialized wire payload.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "provider_wire_kind", rename_all = "snake_case")]
pub enum CompiledProviderPayload {
    Anthropic(AnthropicWirePayload),
    OpenAi(OpenAiWirePayload),
    Gemini(GeminiWirePayload),
    DeepSeek(DeepSeekWirePayload),
}

impl CompiledProviderPayload {
    /// Converts the compiled payload into a single top-level JSON [`Value`] ready for HTTP transport.
    pub fn to_json_value(&self) -> Value {
        serde_json::to_value(self).unwrap_or(Value::Null)
    }
}

/// Stateless renderer transforming compiled logical components into [`CompiledProviderPayload`].
#[derive(Debug, Clone, Default)]
pub struct WireFormatter;

impl WireFormatter {
    /// Renders all compiled prefix & turn components for `plan.provider`.
    #[allow(clippy::too_many_arguments)]
    pub fn format(
        &self,
        model_id: &str,
        system_blocks: &[(String, Option<CacheControlDirective>)],
        tools: &[ToolSchemaSpec],
        tools_breakpoint: Option<&CacheControlDirective>,
        messages: &[ContextMessage],
        plan: &BreakpointPlan,
    ) -> CompiledProviderPayload {
        match plan.provider {
            ProviderFamily::Anthropic | ProviderFamily::OpenRouter => {
                CompiledProviderPayload::Anthropic(self.format_anthropic(
                    model_id,
                    system_blocks,
                    tools,
                    tools_breakpoint,
                    messages,
                ))
            }
            ProviderFamily::OpenAi => CompiledProviderPayload::OpenAi(self.format_openai(
                model_id,
                system_blocks,
                tools,
                messages,
                plan.openai_prompt_cache_key.clone(),
            )),
            ProviderFamily::Gemini => CompiledProviderPayload::Gemini(self.format_gemini(
                model_id,
                system_blocks,
                tools,
                messages,
                plan,
            )),
            ProviderFamily::DeepSeek | ProviderFamily::LocalLlama => {
                CompiledProviderPayload::DeepSeek(self.format_deepseek(
                    model_id,
                    system_blocks,
                    tools,
                    messages,
                ))
            }
        }
    }

    fn format_anthropic(
        &self,
        model_id: &str,
        system_blocks: &[(String, Option<CacheControlDirective>)],
        tools: &[ToolSchemaSpec],
        tools_breakpoint: Option<&CacheControlDirective>,
        messages: &[ContextMessage],
    ) -> AnthropicWirePayload {
        let mut bp_count = 0_usize;

        // 1. System blocks array
        let mut wire_system = Vec::with_capacity(system_blocks.len());
        for (text, directive_opt) in system_blocks {
            if text.is_empty() {
                continue;
            }
            let mut obj = json!({
                "type": "text",
                "text": text,
            });
            if let Some(dir) = directive_opt {
                obj["cache_control"] = anthropic_cache_control_json(dir);
                bp_count += 1;
            }
            wire_system.push(obj);
        }

        // 2. Canonical tools array (attach breakpoint to the final tool when requested)
        let mut wire_tools = Vec::with_capacity(tools.len());
        for (idx, tool) in tools.iter().enumerate() {
            let mut t_obj = json!({
                "name": tool.name,
                "description": tool.description,
                "input_schema": tool.parameters_schema,
            });
            if idx + 1 == tools.len() {
                if let Some(dir) = tools_breakpoint {
                    t_obj["cache_control"] = anthropic_cache_control_json(dir);
                    bp_count += 1;
                }
            }
            wire_tools.push(t_obj);
        }

        // 3. Strictly alternating user/assistant messages with tool_use & tool_result blocks
        let mut wire_messages: Vec<(String, Vec<Value>)> = Vec::new();
        for msg in messages {
            let target_role = match msg.role {
                ContextRole::Assistant => "assistant",
                ContextRole::User | ContextRole::Tool => "user",
                ContextRole::System | ContextRole::Developer => continue,
            };

            let mut rendered_blocks = render_anthropic_parts(&msg.parts);
            if rendered_blocks.is_empty() {
                continue;
            }
            if let Some(dir) = &msg.cache_control {
                if let Some(last_block) = rendered_blocks.last_mut() {
                    last_block["cache_control"] = anthropic_cache_control_json(dir);
                    bp_count += 1;
                }
            }

            if let Some((prev_role, prev_blocks)) = wire_messages.last_mut() {
                if prev_role == target_role {
                    prev_blocks.extend(rendered_blocks);
                    continue;
                }
            }
            wire_messages.push((target_role.to_owned(), rendered_blocks));
        }

        let finalized_messages = wire_messages
            .into_iter()
            .map(|(role, content)| {
                json!({
                    "role": role,
                    "content": content,
                })
            })
            .collect();

        AnthropicWirePayload {
            model: model_id.to_owned(),
            system: wire_system,
            tools: wire_tools,
            messages: finalized_messages,
            explicit_breakpoint_count: bp_count,
        }
    }

    fn format_openai(
        &self,
        model_id: &str,
        system_blocks: &[(String, Option<CacheControlDirective>)],
        tools: &[ToolSchemaSpec],
        messages: &[ContextMessage],
        prompt_cache_key: Option<String>,
    ) -> OpenAiWirePayload {
        let wire_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters_schema,
                        "strict": t.strict,
                    }
                })
            })
            .collect();

        let mut wire_messages = Vec::new();
        let joined_sys: String = system_blocks
            .iter()
            .map(|(t, _)| t.as_str())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !joined_sys.is_empty() {
            wire_messages.push(json!({
                "role": "developer",
                "content": joined_sys,
            }));
        }

        for msg in messages {
            append_openai_compatible_messages(&mut wire_messages, msg, true, &mut 0);
        }

        OpenAiWirePayload {
            model: model_id.to_owned(),
            prompt_cache_key,
            tools: wire_tools,
            messages: wire_messages,
        }
    }

    fn format_gemini(
        &self,
        model_id: &str,
        system_blocks: &[(String, Option<CacheControlDirective>)],
        tools: &[ToolSchemaSpec],
        messages: &[ContextMessage],
        plan: &BreakpointPlan,
    ) -> GeminiWirePayload {
        let sys_parts: Vec<Value> = system_blocks
            .iter()
            .filter(|(t, _)| !t.is_empty())
            .map(|(t, _)| json!({ "text": t }))
            .collect();
        let system_instruction = if sys_parts.is_empty() {
            None
        } else {
            Some(json!({ "parts": sys_parts }))
        };

        let func_decls: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "name": t.name,
                    "description": t.description,
                    "parameters": t.parameters_schema,
                })
            })
            .collect();
        let wire_tools = if func_decls.is_empty() {
            Vec::new()
        } else {
            vec![json!({ "functionDeclarations": func_decls })]
        };

        let contents: Vec<Value> = messages
            .iter()
            .filter_map(render_gemini_content)
            .collect();

        let cached_content_request = plan.gemini_split.as_ref().and_then(|split| {
            if !split.should_create_cached_content {
                return None;
            }
            Some(json!({
                "model": model_id,
                "displayName": format!("aumn_cache_{}", split.cache_resource_fingerprint.short()),
                "systemInstruction": system_instruction,
                "tools": wire_tools,
                "ttl": format!("{}s", split.recommended_ttl_secs),
            }))
        });

        GeminiWirePayload {
            model: model_id.to_owned(),
            cached_content_request,
            system_instruction,
            tools: wire_tools,
            contents,
        }
    }

    fn format_deepseek(
        &self,
        model_id: &str,
        system_blocks: &[(String, Option<CacheControlDirective>)],
        tools: &[ToolSchemaSpec],
        messages: &[ContextMessage],
    ) -> DeepSeekWirePayload {
        let wire_tools: Vec<Value> = tools
            .iter()
            .map(|t| {
                json!({
                    "type": "function",
                    "function": {
                        "name": t.name,
                        "description": t.description,
                        "parameters": t.parameters_schema,
                    }
                })
            })
            .collect();

        let mut wire_messages = Vec::new();
        let joined_sys: String = system_blocks
            .iter()
            .map(|(t, _)| t.as_str())
            .filter(|t| !t.is_empty())
            .collect::<Vec<_>>()
            .join("\n\n");
        if !joined_sys.is_empty() {
            wire_messages.push(json!({
                "role": "system",
                "content": joined_sys,
            }));
        }

        // DeepSeek multi-turn reasoning specification: strip `Thinking` blocks from prior turns
        // so historical reasoning traces do not corrupt or bloat disk-KV prefix cache continuity.
        let mut stripped_thinking = 0_usize;
        for msg in messages {
            append_openai_compatible_messages(
                &mut wire_messages,
                msg,
                false,
                &mut stripped_thinking,
            );
        }

        DeepSeekWirePayload {
            model: model_id.to_owned(),
            tools: wire_tools,
            messages: wire_messages,
            stripped_historical_thinking_blocks: stripped_thinking,
        }
    }
}

fn anthropic_cache_control_json(dir: &CacheControlDirective) -> Value {
    json!({
        "type": "ephemeral",
        "ttl": dir.ttl.anthropic_ttl_label(),
    })
}

fn render_anthropic_parts(parts: &[ContentPart]) -> Vec<Value> {
    let mut blocks = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            ContentPart::Text { text } => {
                if !text.is_empty() {
                    blocks.push(json!({ "type": "text", "text": text }));
                }
            }
            ContentPart::Thinking {
                thinking,
                signature,
            } => {
                let mut b = json!({ "type": "thinking", "thinking": thinking });
                if let Some(sig) = signature {
                    b["signature"] = Value::String(sig.clone());
                }
                blocks.push(b);
            }
            ContentPart::ToolUse {
                call_id,
                tool_name,
                arguments,
            } => {
                blocks.push(json!({
                    "type": "tool_use",
                    "id": call_id,
                    "name": tool_name,
                    "input": arguments,
                }));
            }
            ContentPart::ToolResult {
                call_id,
                content,
                is_error,
                offloaded,
                ..
            } => {
                let body = offloaded
                    .as_ref()
                    .map_or(content.as_str(), |h| h.preview_text.as_str());
                blocks.push(json!({
                    "type": "tool_result",
                    "tool_use_id": call_id,
                    "is_error": is_error,
                    "content": body,
                }));
            }
            ContentPart::Image {
                media_type,
                uri_or_hash,
                ..
            } => {
                blocks.push(json!({
                    "type": "image",
                    "source": {
                        "type": "url",
                        "media_type": media_type,
                        "url": uri_or_hash,
                    }
                }));
            }
            other => {
                blocks.push(json!({
                    "type": "text",
                    "text": other.render_for_text_budget(),
                }));
            }
        }
    }
    blocks
}

fn append_openai_compatible_messages(
    out: &mut Vec<Value>,
    msg: &ContextMessage,
    retain_thinking_as_note: bool,
    stripped_thinking_counter: &mut usize,
) {
    let mut prose_chunks = Vec::new();
    let mut tool_calls = Vec::new();
    let mut tool_results = Vec::new();

    for part in &msg.parts {
        match part {
            ContentPart::Text { text } => {
                if !text.is_empty() {
                    prose_chunks.push(text.clone());
                }
            }
            ContentPart::Thinking { thinking, .. } => {
                if retain_thinking_as_note {
                    let _ = thinking;
                } else {
                    *stripped_thinking_counter += 1;
                }
            }
            ContentPart::ToolUse {
                call_id,
                tool_name,
                arguments,
            } => {
                tool_calls.push(json!({
                    "id": call_id,
                    "type": "function",
                    "function": {
                        "name": tool_name,
                        "arguments": serde_json::to_string(arguments).unwrap_or_else(|_| "{}".to_owned()),
                    }
                }));
            }
            ContentPart::ToolResult {
                call_id,
                content,
                offloaded,
                ..
            } => {
                let body = offloaded
                    .as_ref()
                    .map_or_else(|| content.clone(), |h| h.preview_text.clone());
                tool_results.push((call_id.clone(), body));
            }
            other => {
                prose_chunks.push(other.render_for_text_budget());
            }
        }
    }

    if !tool_calls.is_empty() || (msg.role == ContextRole::Assistant && !prose_chunks.is_empty()) {
        let mut a_obj = json!({
            "role": "assistant",
            "content": if prose_chunks.is_empty() { Value::Null } else { Value::String(prose_chunks.join("\n")) },
        });
        if !tool_calls.is_empty() {
            a_obj["tool_calls"] = Value::Array(tool_calls);
        }
        out.push(a_obj);
    } else if !prose_chunks.is_empty() && msg.role != ContextRole::Tool {
        out.push(json!({
            "role": msg.role.as_str(),
            "content": prose_chunks.join("\n"),
        }));
    }

    for (call_id, body) in tool_results {
        out.push(json!({
            "role": "tool",
            "tool_call_id": call_id,
            "content": body,
        }));
    }
}

fn render_gemini_content(msg: &ContextMessage) -> Option<Value> {
    if matches!(msg.role, ContextRole::System | ContextRole::Developer) {
        return None;
    }
    let gemini_role = match msg.role {
        ContextRole::Assistant => "model",
        _ => "user",
    };

    let mut parts = Vec::new();
    for part in &msg.parts {
        match part {
            ContentPart::Text { text } => {
                if !text.is_empty() {
                    parts.push(json!({ "text": text }));
                }
            }
            ContentPart::ToolUse {
                tool_name,
                arguments,
                ..
            } => {
                parts.push(json!({
                    "functionCall": {
                        "name": tool_name,
                        "args": arguments,
                    }
                }));
            }
            ContentPart::ToolResult {
                call_id,
                tool_name,
                content,
                offloaded,
                ..
            } => {
                let body = offloaded
                    .as_ref()
                    .map_or(content.as_str(), |h| h.preview_text.as_str());
                parts.push(json!({
                    "functionResponse": {
                        "name": tool_name.as_deref().unwrap_or(call_id.as_str()),
                        "response": { "result": body },
                    }
                }));
            }
            ContentPart::Thinking { .. } => {}
            other => {
                parts.push(json!({ "text": other.render_for_text_budget() }));
            }
        }
    }

    if parts.is_empty() {
        None
    } else {
        Some(json!({
            "role": gemini_role,
            "parts": parts,
        }))
    }
}
