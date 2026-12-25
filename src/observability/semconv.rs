//! OpenTelemetry GenAI Semantic Conventions (OTel v1.30+ GenAI specification).
//!
//! Defines canonical attribute keys, typed `AttributeValue` containers with UTF-8
//! character-boundary safe truncation, content capture redaction policies, and
//! typed attribute builders for `gen_ai.chat`, `gen_ai.execute_tool`,
//! `gen_ai.embeddings`, and `gen_ai.agent.handoff`.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

pub const GEN_AI_SYSTEM: &str = "gen_ai.system";
pub const GEN_AI_OPERATION_NAME: &str = "gen_ai.operation.name";
pub const GEN_AI_REQUEST_MODEL: &str = "gen_ai.request.model";
pub const GEN_AI_RESPONSE_MODEL: &str = "gen_ai.response.model";
pub const GEN_AI_REQUEST_MAX_TOKENS: &str = "gen_ai.request.max_tokens";
pub const GEN_AI_REQUEST_TEMPERATURE: &str = "gen_ai.request.temperature";
pub const GEN_AI_REQUEST_TOP_P: &str = "gen_ai.request.top_p";
pub const GEN_AI_REQUEST_TOP_K: &str = "gen_ai.request.top_k";
pub const GEN_AI_REQUEST_FREQUENCY_PENALTY: &str = "gen_ai.request.frequency_penalty";
pub const GEN_AI_REQUEST_PRESENCE_PENALTY: &str = "gen_ai.request.presence_penalty";
pub const GEN_AI_REQUEST_STOP_SEQUENCES: &str = "gen_ai.request.stop_sequences";
pub const GEN_AI_REQUEST_SEED: &str = "gen_ai.request.seed";
pub const GEN_AI_REQUEST_ENCODING_FORMATS: &str = "gen_ai.request.encoding_formats";
pub const GEN_AI_RESPONSE_ID: &str = "gen_ai.response.id";
pub const GEN_AI_RESPONSE_FINISH_REASONS: &str = "gen_ai.response.finish_reasons";

pub const GEN_AI_USAGE_INPUT_TOKENS: &str = "gen_ai.usage.input_tokens";
pub const GEN_AI_USAGE_OUTPUT_TOKENS: &str = "gen_ai.usage.output_tokens";
pub const GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS: &str = "gen_ai.usage.cache_read_input_tokens";
pub const GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS: &str =
    "gen_ai.usage.cache_creation_input_tokens";
pub const GEN_AI_USAGE_REASONING_TOKENS: &str = "gen_ai.usage.reasoning_tokens";
pub const GEN_AI_USAGE_TOTAL_TOKENS: &str = "gen_ai.usage.total_tokens";
pub const GEN_AI_TOKEN_TYPE: &str = "gen_ai.token.type";

pub const GEN_AI_TOOL_NAME: &str = "gen_ai.tool.name";
pub const GEN_AI_TOOL_TYPE: &str = "gen_ai.tool.type";
pub const GEN_AI_TOOL_CALL_ID: &str = "gen_ai.tool.call.id";
pub const GEN_AI_TOOL_DESCRIPTION: &str = "gen_ai.tool.description";
pub const GEN_AI_TOOL_ARGUMENTS: &str = "gen_ai.tool.arguments";
pub const GEN_AI_TOOL_RESULT: &str = "gen_ai.tool.result";
pub const GEN_AI_TOOL_IS_ERROR: &str = "gen_ai.tool.is_error";

pub const GEN_AI_AGENT_ID: &str = "gen_ai.agent.id";
pub const GEN_AI_AGENT_NAME: &str = "gen_ai.agent.name";
pub const GEN_AI_AGENT_DESCRIPTION: &str = "gen_ai.agent.description";
pub const GEN_AI_AGENT_HANDOFF_FROM: &str = "gen_ai.agent.handoff.from";
pub const GEN_AI_AGENT_HANDOFF_TO: &str = "gen_ai.agent.handoff.to";
pub const GEN_AI_AGENT_HANDOFF_REASON: &str = "gen_ai.agent.handoff.reason";
pub const GEN_AI_AGENT_HANDOFF_CONTEXT_BYTES: &str = "gen_ai.agent.handoff.context_bytes";
pub const GEN_AI_CONVERSATION_ID: &str = "gen_ai.conversation.id";
pub const GEN_AI_USER_ID: &str = "gen_ai.user.id";
pub const GEN_AI_CHANNEL_ID: &str = "gen_ai.channel.id";
pub const GEN_AI_SKILL_NAME: &str = "gen_ai.skill.name";
pub const GEN_AI_WORKFLOW_ID: &str = "gen_ai.workflow.id";

pub const GEN_AI_EMBEDDINGS_DIMENSION_COUNT: &str = "gen_ai.embeddings.dimension.count";
pub const GEN_AI_EMBEDDINGS_BATCH_SIZE: &str = "gen_ai.embeddings.batch_size";
pub const GEN_AI_SERVER_TTFT_MS: &str = "gen_ai.server.time_to_first_token_ms";
pub const GEN_AI_SERVER_TPOT_MS: &str = "gen_ai.server.time_per_output_token_ms";
pub const SERVER_ADDRESS: &str = "server.address";
pub const SERVER_PORT: &str = "server.port";
pub const ERROR_TYPE: &str = "error.type";
pub const EXCEPTION_TYPE: &str = "exception.type";
pub const EXCEPTION_MESSAGE: &str = "exception.message";

pub const EVENT_GEN_AI_SYSTEM_MESSAGE: &str = "gen_ai.system.message";
pub const EVENT_GEN_AI_USER_MESSAGE: &str = "gen_ai.user.message";
pub const EVENT_GEN_AI_ASSISTANT_MESSAGE: &str = "gen_ai.assistant.message";
pub const EVENT_GEN_AI_TOOL_MESSAGE: &str = "gen_ai.tool.message";
pub const EVENT_GEN_AI_CHOICE: &str = "gen_ai.choice";
pub const EVENT_EXCEPTION: &str = "exception";

/// Truncate a UTF-8 string cleanly on a Unicode scalar boundary without panicking on CJK/emoji.
pub fn truncate_utf8_chars(input: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    for (char_count, (byte_idx, _)) in input.char_indices().enumerate() {
        if char_count == max_chars {
            let mut out = String::with_capacity(byte_idx + 3);
            out.push_str(&input[..byte_idx]);
            out.push_str("...");
            return out;
        }
    }
    input.to_owned()
}

/// Typed OpenTelemetry attribute value matching the OTLP `AnyValue` specification.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "snake_case")]
pub enum AttributeValue {
    String(String),
    Bool(bool),
    I64(i64),
    F64(f64),
    StringArray(Vec<String>),
    BoolArray(Vec<bool>),
    I64Array(Vec<i64>),
    F64Array(Vec<f64>),
}

impl AttributeValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::String(s) => Some(s.as_str()),
            _ => None,
        }
    }

    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Self::I64(v) => Some(*v),
            _ => None,
        }
    }

    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Self::F64(v) => Some(*v),
            Self::I64(v) => Some(*v as f64),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn clamped(self, limits: &AttributeLimits) -> Self {
        match self {
            Self::String(s) => Self::String(truncate_utf8_chars(&s, limits.max_string_chars)),
            Self::StringArray(mut arr) => {
                arr.truncate(limits.max_array_len);
                for item in &mut arr {
                    *item = truncate_utf8_chars(item, limits.max_string_chars);
                }
                Self::StringArray(arr)
            }
            Self::BoolArray(mut arr) => {
                arr.truncate(limits.max_array_len);
                Self::BoolArray(arr)
            }
            Self::I64Array(mut arr) => {
                arr.truncate(limits.max_array_len);
                Self::I64Array(arr)
            }
            Self::F64Array(mut arr) => {
                arr.truncate(limits.max_array_len);
                Self::F64Array(arr)
            }
            primitive => primitive,
        }
    }
}

impl From<&str> for AttributeValue {
    fn from(value: &str) -> Self {
        Self::String(value.to_owned())
    }
}
impl From<String> for AttributeValue {
    fn from(value: String) -> Self {
        Self::String(value)
    }
}
impl From<bool> for AttributeValue {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}
impl From<i64> for AttributeValue {
    fn from(value: i64) -> Self {
        Self::I64(value)
    }
}
impl From<u64> for AttributeValue {
    fn from(value: u64) -> Self {
        Self::I64(i64::try_from(value).unwrap_or(i64::MAX))
    }
}
impl From<f64> for AttributeValue {
    fn from(value: f64) -> Self {
        Self::F64(value)
    }
}
impl From<Vec<String>> for AttributeValue {
    fn from(value: Vec<String>) -> Self {
        Self::StringArray(value)
    }
}

fn insert_attr(
    map: &mut BTreeMap<String, AttributeValue>,
    key: &str,
    val: impl Into<AttributeValue>,
) {
    map.insert(key.to_owned(), val.into());
}

fn insert_opt_str(map: &mut BTreeMap<String, AttributeValue>, key: &str, val: &Option<String>) {
    if let Some(s) = val {
        map.insert(key.to_owned(), AttributeValue::from(s.as_str()));
    }
}

/// Resource and Span attribute limits per OpenTelemetry SDK specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttributeLimits {
    pub max_attributes: usize,
    pub max_string_chars: usize,
    pub max_array_len: usize,
    pub max_events: usize,
    pub max_links: usize,
}

impl Default for AttributeLimits {
    fn default() -> Self {
        Self {
            max_attributes: 128,
            max_string_chars: 4096,
            max_array_len: 64,
            max_events: 128,
            max_links: 64,
        }
    }
}

/// Policy controlling whether prompt/completion/tool payload bodies are recorded on spans.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ContentCapturePolicy {
    MetadataOnly,
    Truncated { max_chars: usize },
    #[default]
    Full,
}

impl ContentCapturePolicy {
    pub fn apply(&self, content: &str) -> Option<String> {
        match self {
            Self::MetadataOnly => None,
            Self::Truncated { max_chars } => Some(truncate_utf8_chars(content, *max_chars)),
            Self::Full => Some(content.to_owned()),
        }
    }
}

/// Standardized `gen_ai.operation.name` taxonomy.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GenAiOperationKind {
    Chat,
    TextCompletion,
    ExecuteTool,
    Embeddings,
    AgentHandoff,
    CreateAgent,
    InvokeAgent,
    RetrieveKnowledge,
    Custom(String),
}

impl GenAiOperationKind {
    pub fn as_otel_operation_name(&self) -> &str {
        match self {
            Self::Chat => "chat",
            Self::TextCompletion => "text_completion",
            Self::ExecuteTool => "execute_tool",
            Self::Embeddings => "embeddings",
            Self::AgentHandoff => "agent.handoff",
            Self::CreateAgent => "create_agent",
            Self::InvokeAgent => "invoke_agent",
            Self::RetrieveKnowledge => "retrieve_knowledge",
            Self::Custom(name) => name.as_str(),
        }
    }

    pub fn canonical_span_prefix(&self) -> String {
        format!("gen_ai.{}", self.as_otel_operation_name())
    }

    pub fn format_span_name(&self, target: Option<&str>) -> String {
        let prefix = self.canonical_span_prefix();
        match target.map(str::trim).filter(|s| !s.is_empty()) {
            Some(t) => format!("{prefix} {t}"),
            None => prefix,
        }
    }

    pub fn from_otel_str(raw: &str) -> Self {
        match raw.strip_prefix("gen_ai.").unwrap_or(raw) {
            "chat" => Self::Chat,
            "text_completion" => Self::TextCompletion,
            "execute_tool" => Self::ExecuteTool,
            "embeddings" => Self::Embeddings,
            "agent.handoff" => Self::AgentHandoff,
            "create_agent" => Self::CreateAgent,
            "invoke_agent" => Self::InvokeAgent,
            "retrieve_knowledge" => Self::RetrieveKnowledge,
            other => Self::Custom(other.to_owned()),
        }
    }
}

impl fmt::Display for GenAiOperationKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_otel_operation_name())
    }
}

/// Standardized `gen_ai.system` provider identifier.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum GenAiSystem {
    OpenAi,
    Anthropic,
    GoogleGemini,
    GoogleVertexAi,
    AwsBedrock,
    AzureOpenAi,
    DeepSeek,
    MistralAi,
    Cohere,
    Ollama,
    XAi,
    OpenRouter,
    Custom(String),
}

impl GenAiSystem {
    pub fn as_str(&self) -> &str {
        match self {
            Self::OpenAi => "openai",
            Self::Anthropic => "anthropic",
            Self::GoogleGemini => "gcp.gemini",
            Self::GoogleVertexAi => "gcp.vertex_ai",
            Self::AwsBedrock => "aws.bedrock",
            Self::AzureOpenAi => "az.ai.openai",
            Self::DeepSeek => "deepseek",
            Self::MistralAi => "mistral_ai",
            Self::Cohere => "cohere",
            Self::Ollama => "ollama",
            Self::XAi => "xai",
            Self::OpenRouter => "openrouter",
            Self::Custom(s) => s.as_str(),
        }
    }

    pub fn from_provider_str(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "openai" => Self::OpenAi,
            "anthropic" | "claude" => Self::Anthropic,
            "gemini" | "gcp.gemini" | "google" => Self::GoogleGemini,
            "vertex" | "vertex_ai" | "gcp.vertex_ai" => Self::GoogleVertexAi,
            "bedrock" | "aws.bedrock" => Self::AwsBedrock,
            "azure" | "az.ai.openai" | "azure_openai" => Self::AzureOpenAi,
            "deepseek" => Self::DeepSeek,
            "mistral" | "mistral_ai" => Self::MistralAi,
            "cohere" => Self::Cohere,
            "ollama" => Self::Ollama,
            "xai" | "grok" => Self::XAi,
            "openrouter" => Self::OpenRouter,
            other => Self::Custom(other.to_owned()),
        }
    }
}

/// Token usage record attached to LLM completions and embeddings calls.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct GenAiTokenUsage {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub cache_read_input_tokens: u64,
    pub cache_creation_input_tokens: u64,
    pub reasoning_tokens: u64,
}

impl GenAiTokenUsage {
    pub const fn new(input_tokens: u64, output_tokens: u64) -> Self {
        Self {
            input_tokens,
            output_tokens,
            cache_read_input_tokens: 0,
            cache_creation_input_tokens: 0,
            reasoning_tokens: 0,
        }
    }

    pub const fn with_cache(mut self, cache_read: u64, cache_creation: u64) -> Self {
        self.cache_read_input_tokens = cache_read;
        self.cache_creation_input_tokens = cache_creation;
        self
    }

    pub const fn with_reasoning(mut self, reasoning_tokens: u64) -> Self {
        self.reasoning_tokens = reasoning_tokens;
        self
    }

    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens
            .saturating_add(self.output_tokens)
            .saturating_add(self.cache_read_input_tokens)
            .saturating_add(self.cache_creation_input_tokens)
    }

    pub fn accumulate(&mut self, other: &Self) {
        self.input_tokens = self.input_tokens.saturating_add(other.input_tokens);
        self.output_tokens = self.output_tokens.saturating_add(other.output_tokens);
        self.cache_read_input_tokens = self
            .cache_read_input_tokens
            .saturating_add(other.cache_read_input_tokens);
        self.cache_creation_input_tokens = self
            .cache_creation_input_tokens
            .saturating_add(other.cache_creation_input_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
    }

    pub fn write_attributes(&self, attrs: &mut BTreeMap<String, AttributeValue>) {
        insert_attr(attrs, GEN_AI_USAGE_INPUT_TOKENS, self.input_tokens);
        insert_attr(attrs, GEN_AI_USAGE_OUTPUT_TOKENS, self.output_tokens);
        if self.cache_read_input_tokens > 0 {
            insert_attr(
                attrs,
                GEN_AI_USAGE_CACHE_READ_INPUT_TOKENS,
                self.cache_read_input_tokens,
            );
        }
        if self.cache_creation_input_tokens > 0 {
            insert_attr(
                attrs,
                GEN_AI_USAGE_CACHE_CREATION_INPUT_TOKENS,
                self.cache_creation_input_tokens,
            );
        }
        if self.reasoning_tokens > 0 {
            insert_attr(attrs, GEN_AI_USAGE_REASONING_TOKENS, self.reasoning_tokens);
        }
        insert_attr(attrs, GEN_AI_USAGE_TOTAL_TOKENS, self.total_tokens());
    }
}

/// Typed descriptor for a `gen_ai.chat` span.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSpanAttributes {
    pub system: GenAiSystem,
    pub request_model: String,
    pub response_model: Option<String>,
    pub response_id: Option<String>,
    pub max_tokens: Option<u64>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    pub top_k: Option<f64>,
    pub stop_sequences: Vec<String>,
    pub finish_reasons: Vec<String>,
    pub usage: Option<GenAiTokenUsage>,
    pub ttft_ms: Option<f64>,
    pub tpot_ms: Option<f64>,
    pub agent_name: Option<String>,
    pub conversation_id: Option<String>,
    pub server_address: Option<String>,
    pub server_port: Option<u16>,
}

impl ChatSpanAttributes {
    pub fn new(system: GenAiSystem, request_model: impl Into<String>) -> Self {
        Self {
            system,
            request_model: request_model.into(),
            response_model: None,
            response_id: None,
            max_tokens: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: Vec::new(),
            finish_reasons: Vec::new(),
            usage: None,
            ttft_ms: None,
            tpot_ms: None,
            agent_name: None,
            conversation_id: None,
            server_address: None,
            server_port: None,
        }
    }

    pub fn to_attribute_map(&self) -> BTreeMap<String, AttributeValue> {
        let mut map = BTreeMap::new();
        insert_attr(&mut map, GEN_AI_SYSTEM, self.system.as_str());
        insert_attr(
            &mut map,
            GEN_AI_OPERATION_NAME,
            GenAiOperationKind::Chat.as_otel_operation_name(),
        );
        insert_attr(&mut map, GEN_AI_REQUEST_MODEL, self.request_model.as_str());
        insert_opt_str(&mut map, GEN_AI_RESPONSE_MODEL, &self.response_model);
        insert_opt_str(&mut map, GEN_AI_RESPONSE_ID, &self.response_id);
        insert_opt_str(&mut map, GEN_AI_AGENT_NAME, &self.agent_name);
        insert_opt_str(&mut map, GEN_AI_CONVERSATION_ID, &self.conversation_id);
        insert_opt_str(&mut map, SERVER_ADDRESS, &self.server_address);
        if let Some(v) = self.max_tokens {
            insert_attr(&mut map, GEN_AI_REQUEST_MAX_TOKENS, v);
        }
        if let Some(v) = self.temperature {
            insert_attr(&mut map, GEN_AI_REQUEST_TEMPERATURE, v);
        }
        if let Some(v) = self.top_p {
            insert_attr(&mut map, GEN_AI_REQUEST_TOP_P, v);
        }
        if let Some(v) = self.top_k {
            insert_attr(&mut map, GEN_AI_REQUEST_TOP_K, v);
        }
        if !self.stop_sequences.is_empty() {
            insert_attr(&mut map, GEN_AI_REQUEST_STOP_SEQUENCES, self.stop_sequences.clone());
        }
        if !self.finish_reasons.is_empty() {
            insert_attr(&mut map, GEN_AI_RESPONSE_FINISH_REASONS, self.finish_reasons.clone());
        }
        if let Some(ref usage) = self.usage {
            usage.write_attributes(&mut map);
        }
        if let Some(v) = self.ttft_ms {
            insert_attr(&mut map, GEN_AI_SERVER_TTFT_MS, v);
        }
        if let Some(v) = self.tpot_ms {
            insert_attr(&mut map, GEN_AI_SERVER_TPOT_MS, v);
        }
        if let Some(port) = self.server_port {
            insert_attr(&mut map, SERVER_PORT, i64::from(port));
        }
        map
    }
}

/// Typed descriptor for a `gen_ai.execute_tool` span.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolExecutionAttributes {
    pub tool_name: String,
    pub tool_type: String,
    pub tool_call_id: Option<String>,
    pub description: Option<String>,
    pub arguments_json: Option<String>,
    pub result_preview: Option<String>,
    pub is_error: bool,
    pub agent_name: Option<String>,
}

impl ToolExecutionAttributes {
    pub fn new(tool_name: impl Into<String>) -> Self {
        Self {
            tool_name: tool_name.into(),
            tool_type: "function".to_owned(),
            tool_call_id: None,
            description: None,
            arguments_json: None,
            result_preview: None,
            is_error: false,
            agent_name: None,
        }
    }

    pub fn to_attribute_map(&self, policy: ContentCapturePolicy) -> BTreeMap<String, AttributeValue> {
        let mut map = BTreeMap::new();
        insert_attr(
            &mut map,
            GEN_AI_OPERATION_NAME,
            GenAiOperationKind::ExecuteTool.as_otel_operation_name(),
        );
        insert_attr(&mut map, GEN_AI_TOOL_NAME, self.tool_name.as_str());
        insert_attr(&mut map, GEN_AI_TOOL_TYPE, self.tool_type.as_str());
        insert_attr(&mut map, GEN_AI_TOOL_IS_ERROR, self.is_error);
        insert_opt_str(&mut map, GEN_AI_TOOL_CALL_ID, &self.tool_call_id);
        insert_opt_str(&mut map, GEN_AI_TOOL_DESCRIPTION, &self.description);
        insert_opt_str(&mut map, GEN_AI_AGENT_NAME, &self.agent_name);
        if let Some(ref args) = self.arguments_json
            && let Some(captured) = policy.apply(args)
        {
            insert_attr(&mut map, GEN_AI_TOOL_ARGUMENTS, captured);
        }
        if let Some(ref res) = self.result_preview
            && let Some(captured) = policy.apply(res)
        {
            insert_attr(&mut map, GEN_AI_TOOL_RESULT, captured);
        }
        map
    }
}

/// Typed descriptor for a `gen_ai.embeddings` span.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddingsAttributes {
    pub system: GenAiSystem,
    pub model: String,
    pub dimension_count: Option<u64>,
    pub batch_size: u64,
    pub encoding_formats: Vec<String>,
    pub input_tokens: Option<u64>,
}

impl EmbeddingsAttributes {
    pub fn new(system: GenAiSystem, model: impl Into<String>, batch_size: u64) -> Self {
        Self {
            system,
            model: model.into(),
            dimension_count: None,
            batch_size,
            encoding_formats: vec!["float".to_owned()],
            input_tokens: None,
        }
    }

    pub fn to_attribute_map(&self) -> BTreeMap<String, AttributeValue> {
        let mut map = BTreeMap::new();
        insert_attr(&mut map, GEN_AI_SYSTEM, self.system.as_str());
        insert_attr(
            &mut map,
            GEN_AI_OPERATION_NAME,
            GenAiOperationKind::Embeddings.as_otel_operation_name(),
        );
        insert_attr(&mut map, GEN_AI_REQUEST_MODEL, self.model.as_str());
        insert_attr(&mut map, GEN_AI_EMBEDDINGS_BATCH_SIZE, self.batch_size);
        if let Some(dims) = self.dimension_count {
            insert_attr(&mut map, GEN_AI_EMBEDDINGS_DIMENSION_COUNT, dims);
        }
        if !self.encoding_formats.is_empty() {
            insert_attr(&mut map, GEN_AI_REQUEST_ENCODING_FORMATS, self.encoding_formats.clone());
        }
        if let Some(tokens) = self.input_tokens {
            insert_attr(&mut map, GEN_AI_USAGE_INPUT_TOKENS, tokens);
        }
        map
    }
}

/// Typed descriptor for a `gen_ai.agent.handoff` span between orchestrator and subagents.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentHandoffAttributes {
    pub from_agent: String,
    pub to_agent: String,
    pub reason: Option<String>,
    pub context_bytes: Option<u64>,
    pub conversation_id: Option<String>,
    pub workflow_id: Option<String>,
}

impl AgentHandoffAttributes {
    pub fn new(from_agent: impl Into<String>, to_agent: impl Into<String>) -> Self {
        Self {
            from_agent: from_agent.into(),
            to_agent: to_agent.into(),
            reason: None,
            context_bytes: None,
            conversation_id: None,
            workflow_id: None,
        }
    }

    pub fn to_attribute_map(&self) -> BTreeMap<String, AttributeValue> {
        let mut map = BTreeMap::new();
        insert_attr(
            &mut map,
            GEN_AI_OPERATION_NAME,
            GenAiOperationKind::AgentHandoff.as_otel_operation_name(),
        );
        insert_attr(&mut map, GEN_AI_AGENT_HANDOFF_FROM, self.from_agent.as_str());
        insert_attr(&mut map, GEN_AI_AGENT_HANDOFF_TO, self.to_agent.as_str());
        insert_attr(&mut map, GEN_AI_AGENT_NAME, self.to_agent.as_str());
        insert_opt_str(&mut map, GEN_AI_AGENT_HANDOFF_REASON, &self.reason);
        insert_opt_str(&mut map, GEN_AI_CONVERSATION_ID, &self.conversation_id);
        insert_opt_str(&mut map, GEN_AI_WORKFLOW_ID, &self.workflow_id);
        if let Some(bytes) = self.context_bytes {
            insert_attr(&mut map, GEN_AI_AGENT_HANDOFF_CONTEXT_BYTES, bytes);
        }
        map
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf8_truncation_and_genai_attribute_builders_work() {
        assert_eq!(truncate_utf8_chars("你好世界🚀Agent", 5), "你好世界🚀...");
        let mut chat = ChatSpanAttributes::new(GenAiSystem::Anthropic, "claude-sonnet-4");
        chat.usage = Some(GenAiTokenUsage::new(1200, 350).with_cache(800, 100));
        let attrs = chat.to_attribute_map();
        assert_eq!(attrs[GEN_AI_SYSTEM].as_str(), Some("anthropic"));
        assert_eq!(attrs[GEN_AI_USAGE_TOTAL_TOKENS].as_i64(), Some(2450));
    }
}
