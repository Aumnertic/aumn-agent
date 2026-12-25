//! Core context window representations, provider KV-cache profiles, and segment primitives.

use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::DigestHex;

/// Target LLM provider family governing KV-cache semantics, block sizes, and wire formatting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderFamily {
    /// Anthropic Messages API (explicit `cache_control` breakpoints up to 4 blocks).
    Anthropic,
    /// OpenAI Chat Completions / Responses API (automatic prefix caching >= 1024 tokens, 128 stride).
    OpenAi,
    /// Google Gemini API (`CachedContent` explicit prefix resource or implicit prefix caching).
    Gemini,
    /// DeepSeek Chat / Reasoner API (automatic disk-backed 64-token prefix block caching).
    DeepSeek,
    /// OpenRouter unified gateway forwarding provider-specific cache directives.
    OpenRouter,
    /// Local inference engine (llama.cpp / vLLM / SGLang RadixAttention prefix tree).
    LocalLlama,
}

impl ProviderFamily {
    /// Canonical lowercase identifier string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Anthropic => "anthropic",
            Self::OpenAi => "openai",
            Self::Gemini => "gemini",
            Self::DeepSeek => "deepseek",
            Self::OpenRouter => "openrouter",
            Self::LocalLlama => "local_llama",
        }
    }

    /// Minimum prefix token threshold required before the provider activates KV-cache storage.
    pub fn min_cacheable_tokens(self, model_id: &str) -> usize {
        let lower = model_id.to_ascii_lowercase();
        match self {
            Self::Anthropic => {
                if lower.contains("haiku-4-5") || lower.contains("opus-4-5") {
                    4096
                } else if lower.contains("haiku") {
                    2048
                } else {
                    1024
                }
            }
            Self::OpenAi => 1024,
            Self::Gemini => {
                if lower.contains("pro") {
                    4096
                } else {
                    1024
                }
            }
            Self::DeepSeek => 64,
            Self::OpenRouter => 1024,
            Self::LocalLlama => 32,
        }
    }

    /// Maximum number of explicit cache-control breakpoints supported in a single request.
    pub const fn max_explicit_breakpoints(self) -> usize {
        match self {
            Self::Anthropic | Self::OpenRouter => 4,
            Self::Gemini => 1,
            Self::OpenAi | Self::DeepSeek | Self::LocalLlama => 0,
        }
    }

    /// Whether explicit `cache_control` markers are serialized on wire blocks.
    pub const fn supports_explicit_cache_control(self) -> bool {
        matches!(self, Self::Anthropic | Self::Gemini | Self::OpenRouter)
    }

    /// Token alignment granularity (block stride) used by the provider's prefix KV store.
    pub const fn prefix_block_stride(self) -> usize {
        match self {
            Self::Anthropic => 128,
            Self::OpenAi => 128,
            Self::Gemini => 256,
            Self::DeepSeek => 64,
            Self::OpenRouter => 128,
            Self::LocalLlama => 16,
        }
    }

    /// Relative cost multiplier for writing a cold prefix into the provider's KV cache.
    pub const fn cache_write_multiplier(self, ttl: CacheTtl) -> f64 {
        match self {
            Self::Anthropic | Self::OpenRouter => match ttl {
                CacheTtl::Ephemeral5m => 1.25,
                CacheTtl::Extended1h => 2.0,
                CacheTtl::CustomSeconds(secs) => {
                    if secs <= 300 {
                        1.25
                    } else {
                        2.0
                    }
                }
            },
            Self::Gemini => 1.15,
            Self::OpenAi | Self::DeepSeek | Self::LocalLlama => 1.0,
        }
    }

    /// Relative cost multiplier for reading warm cached prefix tokens vs standard uncached input.
    pub const fn cache_read_multiplier(self) -> f64 {
        match self {
            Self::Anthropic | Self::OpenRouter => 0.10,
            Self::OpenAi => 0.50,
            Self::Gemini => 0.25,
            Self::DeepSeek => 0.10,
            Self::LocalLlama => 0.05,
        }
    }
}

impl fmt::Display for ProviderFamily {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Time-to-live policy for explicit KV-cache breakpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheTtl {
    /// Standard 5-minute sliding ephemeral cache (Anthropic default `5m`).
    Ephemeral5m,
    /// Extended 1-hour cache for long-running coding or research loops (`1h`).
    Extended1h,
    /// Explicit TTL in seconds (used by Gemini `CachedContent`).
    CustomSeconds(u64),
}

impl CacheTtl {
    /// Duration in seconds represented by this TTL setting.
    pub const fn as_seconds(self) -> u64 {
        match self {
            Self::Ephemeral5m => 300,
            Self::Extended1h => 3600,
            Self::CustomSeconds(s) => s,
        }
    }

    /// Anthropic wire string (`"5m"` or `"1h"`).
    pub const fn anthropic_ttl_label(self) -> &'static str {
        match self {
            Self::Ephemeral5m => "5m",
            Self::Extended1h => "1h",
            Self::CustomSeconds(s) => {
                if s <= 300 {
                    "5m"
                } else {
                    "1h"
                }
            }
        }
    }
}

/// Explicit cache control annotation attached to a compiled prefix segment or message block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheControlDirective {
    pub provider: ProviderFamily,
    pub ttl: CacheTtl,
    pub scope_label: String,
    pub cumulative_prefix_tokens: usize,
}

/// Ordering tier governing prefix placement from most static (front) to most dynamic (tail).
///
/// The [`Ord`] implementation orders `Immutable < SessionPinned < SemiStable < Volatile < Ephemeral`
/// so sorting by `StabilityTier` naturally places immutable instructions at byte offset 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StabilityTier {
    /// Never changes across turns or sessions (core agent identity, safety policy).
    Immutable = 0,
    /// Fixed for the duration of a session (sorted tool schemas, project `AGENTS.md`/`CLAUDE.md`).
    SessionPinned = 1,
    /// Changes periodically at checkpoint intervals (compacted session summaries, pinned files).
    SemiStable = 2,
    /// Append-only or turn-varying history (conversation turns, retrieved RAG chunks).
    Volatile = 3,
    /// Single-turn transient data (wall-clock timestamps, current user prompt, scratch reminders).
    Ephemeral = 4,
}

impl StabilityTier {
    /// Expected probability `[0.0, 1.0]` that a block in this tier stays byte-identical next turn.
    pub const fn survival_probability(self) -> f64 {
        match self {
            Self::Immutable => 0.995,
            Self::SessionPinned => 0.97,
            Self::SemiStable => 0.85,
            Self::Volatile => 0.65,
            Self::Ephemeral => 0.05,
        }
    }
}

/// Logical category of a context window slot for quota and diagnostic accounting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextSlotKind {
    /// Static system / developer instructions.
    StaticInstructions,
    /// Canonicalized tool JSON Schema declarations.
    ToolSchemas,
    /// Pinned workspace files, repository maps, and active plans.
    PinnedProjectContext,
    /// Structured session compaction summary and state ledger.
    SessionSummary,
    /// Dynamically retrieved semantic memory / RAG snippets.
    RetrievedMemory,
    /// Chronological conversation history (user, assistant, tool turns).
    ConversationHistory,
    /// Active turn user prompt and scrubbed volatile footer metadata.
    ActiveTurnInput,
    /// Reserved output completion + extended thinking headroom.
    OutputHeadroom,
}

impl ContextSlotKind {
    /// Human-readable snake_case name.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StaticInstructions => "static_instructions",
            Self::ToolSchemas => "tool_schemas",
            Self::PinnedProjectContext => "pinned_project_context",
            Self::SessionSummary => "session_summary",
            Self::RetrievedMemory => "retrieved_memory",
            Self::ConversationHistory => "conversation_history",
            Self::ActiveTurnInput => "active_turn_input",
            Self::OutputHeadroom => "output_headroom",
        }
    }
}

/// Speaker role within a canonical conversation transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContextRole {
    System,
    Developer,
    User,
    Assistant,
    Tool,
}

impl ContextRole {
    /// Wire role identifier string.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Developer => "developer",
            Self::User => "user",
            Self::Assistant => "assistant",
            Self::Tool => "tool",
        }
    }
}

/// Image tokenization fidelity setting for multimodal token estimation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ImageDetailLevel {
    Low,
    High,
    Auto,
}

/// Compact handle replacing an oversized tool payload offloaded to the content-addressed store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactHandleRef {
    pub artifact_id: String,
    pub sha256_hex: String,
    pub original_bytes: usize,
    pub original_tokens: usize,
    pub content_kind: String,
    pub line_count: usize,
    pub preview_text: String,
    pub diagnostic_highlights: Vec<String>,
}

/// Typed multimodal or tool-interaction content block inside a [`ContextMessage`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ContentPart {
    /// Standard UTF-8 prose or code block.
    Text { text: String },
    /// Reasoning / extended thinking trace with optional cryptographic verification signature.
    Thinking {
        thinking: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// Assistant tool invocation block.
    ToolUse {
        call_id: String,
        tool_name: String,
        arguments: Value,
    },
    /// Tool execution output matched by `call_id` to an assistant [`ContentPart::ToolUse`].
    ToolResult {
        call_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        tool_name: Option<String>,
        content: String,
        #[serde(default)]
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        offloaded: Option<ArtifactHandleRef>,
    },
    /// Image reference with pixel dimensions for tile-accurate multimodal token accounting.
    Image {
        media_type: String,
        width: u32,
        height: u32,
        detail: ImageDetailLevel,
        uri_or_hash: String,
    },
    /// Retrieved document or source file excerpt with provenance metadata.
    DocumentChunk {
        source_uri: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        title: Option<String>,
        text: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        start_line: Option<usize>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        end_line: Option<usize>,
    },
    /// Lossless archive recall pointer referencing compacted conversation spans.
    ArchiveReference {
        archive_id: String,
        start_turn: usize,
        end_turn: usize,
        original_tokens: usize,
        summary: String,
        #[serde(default)]
        touched_files: Vec<String>,
    },
}

impl ContentPart {
    /// Renders the textual contribution of this content part for indexing or fallback serialization.
    pub fn render_for_text_budget(&self) -> String {
        match self {
            Self::Text { text } => text.clone(),
            Self::Thinking { thinking, .. } => thinking.clone(),
            Self::ToolUse {
                call_id,
                tool_name,
                arguments,
            } => format!(
                "[tool_use id={call_id} name={tool_name} args={}]",
                serde_json::to_string(arguments).unwrap_or_default()
            ),
            Self::ToolResult {
                call_id,
                content,
                offloaded,
                ..
            } => {
                if let Some(handle) = offloaded {
                    format!(
                        "[tool_result id={call_id} artifact={} original_bytes={}]\n{}",
                        handle.artifact_id, handle.original_bytes, handle.preview_text
                    )
                } else {
                    content.clone()
                }
            }
            Self::Image {
                media_type,
                width,
                height,
                uri_or_hash,
                ..
            } => format!("[image {media_type} {width}x{height} ref={uri_or_hash}]"),
            Self::DocumentChunk {
                source_uri,
                title,
                text,
                start_line,
                end_line,
            } => {
                let header = match (title.as_deref(), start_line, end_line) {
                    (Some(t), Some(s), Some(e)) => format!("--- {t} ({source_uri}:{s}-{e}) ---\n"),
                    (None, Some(s), Some(e)) => format!("--- {source_uri}:{s}-{e} ---\n"),
                    (Some(t), _, _) => format!("--- {t} ({source_uri}) ---\n"),
                    (None, _, _) => format!("--- {source_uri} ---\n"),
                };
                format!("{header}{text}")
            }
            Self::ArchiveReference {
                archive_id,
                start_turn,
                end_turn,
                original_tokens,
                summary,
                touched_files,
            } => {
                let files = if touched_files.is_empty() {
                    String::new()
                } else {
                    format!(" files=[{}]", touched_files.join(", "))
                };
                format!(
                    "[ArchivePointer id={archive_id} turns={start_turn}..={end_turn} tokens={original_tokens}{files}]\n{summary}"
                )
            }
        }
    }
}

/// Canonical conversation message enriched with turn index, relevance, pinning, and cache metadata.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ContextMessage {
    pub message_id: String,
    pub turn_index: usize,
    pub role: ContextRole,
    pub parts: Vec<ContentPart>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default = "default_relevance")]
    pub relevance_score: f64,
    #[serde(default)]
    pub created_unix_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<CacheControlDirective>,
    #[serde(default)]
    pub metadata: BTreeMap<String, String>,
}

const fn default_relevance() -> f64 {
    0.5
}

impl ContextMessage {
    /// Constructs a plain text message for the specified role and turn index.
    pub fn plain(
        message_id: impl Into<String>,
        turn_index: usize,
        role: ContextRole,
        text: impl Into<String>,
    ) -> Self {
        Self {
            message_id: message_id.into(),
            turn_index,
            role,
            parts: vec![ContentPart::Text { text: text.into() }],
            pinned: false,
            relevance_score: 0.5,
            created_unix_ms: 0,
            cache_control: None,
            metadata: BTreeMap::new(),
        }
    }

    /// Convenience constructor for a user turn message.
    pub fn user(turn_index: usize, text: impl Into<String>) -> Self {
        Self::plain(format!("msg_u_{turn_index}"), turn_index, ContextRole::User, text)
    }

    /// Convenience constructor for an assistant prose response.
    pub fn assistant(turn_index: usize, text: impl Into<String>) -> Self {
        Self::plain(
            format!("msg_a_{turn_index}"),
            turn_index,
            ContextRole::Assistant,
            text,
        )
    }

    /// Convenience constructor for an assistant tool-use turn.
    pub fn assistant_tool_use(
        turn_index: usize,
        call_id: impl Into<String>,
        tool_name: impl Into<String>,
        arguments: Value,
    ) -> Self {
        let cid = call_id.into();
        Self {
            message_id: format!("msg_atu_{turn_index}_{cid}"),
            turn_index,
            role: ContextRole::Assistant,
            parts: vec![ContentPart::ToolUse {
                call_id: cid,
                tool_name: tool_name.into(),
                arguments,
            }],
            pinned: false,
            relevance_score: 0.65,
            created_unix_ms: 0,
            cache_control: None,
            metadata: BTreeMap::new(),
        }
    }

    /// Convenience constructor for a tool execution result message.
    pub fn tool_result(
        turn_index: usize,
        call_id: impl Into<String>,
        tool_name: Option<String>,
        content: impl Into<String>,
        is_error: bool,
    ) -> Self {
        let cid = call_id.into();
        Self {
            message_id: format!("msg_tr_{turn_index}_{cid}"),
            turn_index,
            role: ContextRole::Tool,
            parts: vec![ContentPart::ToolResult {
                call_id: cid,
                tool_name,
                content: content.into(),
                is_error,
                offloaded: None,
            }],
            pinned: false,
            relevance_score: if is_error { 0.85 } else { 0.55 },
            created_unix_ms: 0,
            cache_control: None,
            metadata: BTreeMap::new(),
        }
    }

    /// Marks this message as explicitly pinned against discretionary eviction.
    pub fn with_pinned(mut self, pinned: bool) -> Self {
        self.pinned = pinned;
        self
    }

    /// Sets the normalized semantic relevance score `[0.0, 1.0]`.
    pub fn with_relevance(mut self, score: f64) -> Self {
        self.relevance_score = score.clamp(0.0, 1.0);
        self
    }

    /// Collects all `call_id`s invoked by [`ContentPart::ToolUse`] blocks in this message.
    pub fn tool_use_call_ids(&self) -> Vec<&str> {
        self.parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolUse { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Collects all `call_id`s satisfied by [`ContentPart::ToolResult`] blocks in this message.
    pub fn tool_result_call_ids(&self) -> Vec<&str> {
        self.parts
            .iter()
            .filter_map(|p| match p {
                ContentPart::ToolResult { call_id, .. } => Some(call_id.as_str()),
                _ => None,
            })
            .collect()
    }

    /// Returns true if any content part holds an image attachment.
    pub fn has_images(&self) -> bool {
        self.parts.iter().any(|p| matches!(p, ContentPart::Image { .. }))
    }

    /// Concatenates textual rendering of all parts separated by newlines.
    pub fn flattened_text(&self) -> String {
        let mut out = String::new();
        for (idx, part) in self.parts.iter().enumerate() {
            if idx > 0 {
                out.push('\n');
            }
            out.push_str(&part.render_for_text_budget());
        }
        out
    }
}

/// Tool definition registered in the active context window.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSchemaSpec {
    pub name: String,
    pub description: String,
    pub parameters_schema: Value,
    #[serde(default)]
    pub strict: bool,
    #[serde(default)]
    pub deferrable: bool,
    #[serde(default = "default_priority")]
    pub priority: u16,
    #[serde(default)]
    pub tags: Vec<String>,
}

const fn default_priority() -> u16 {
    500
}

/// Project file, workspace ruleset, or retrieved knowledge document candidate for inclusion.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PinnedResource {
    pub resource_id: String,
    pub uri: String,
    pub title: String,
    pub content: String,
    pub slot_kind: ContextSlotKind,
    pub stability: StabilityTier,
    #[serde(default = "default_priority")]
    pub priority: u16,
    #[serde(default = "default_relevance")]
    pub relevance_score: f64,
    #[serde(default)]
    pub mandatory: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub compact_preview: Option<String>,
}

/// Canonicalized, token-counted block emitted inside a compiled context layout.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledSegment {
    pub segment_id: String,
    pub slot_kind: ContextSlotKind,
    pub stability: StabilityTier,
    pub fingerprint: DigestHex,
    pub token_count: usize,
    pub cumulative_tokens: usize,
    pub content_preview: String,
    pub variant_used: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_turn_range: Option<(usize, usize)>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_directive: Option<CacheControlDirective>,
}

impl CompiledSegment {
    /// Computes a deterministic SHA-256 hex digest over `(slot_kind, role_or_tag, body)`.
    pub fn compute_fingerprint(slot_kind: ContextSlotKind, tag: &str, canonical_body: &str) -> DigestHex {
        let mut hasher = Sha256::new();
        hasher.update(slot_kind.as_str().as_bytes());
        hasher.update(b"\x1f");
        hasher.update(tag.as_bytes());
        hasher.update(b"\x1f");
        hasher.update(canonical_body.as_bytes());
        let bytes = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for b in bytes {
            use std::fmt::Write as _;
            let _ = write!(&mut hex, "{b:02x}");
        }
        DigestHex::new(hex)
    }
}
