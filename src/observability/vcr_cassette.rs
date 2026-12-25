//! VCR Cassette Format, Canonical SHA-256 Request Fingerprinting & Streaming Chunk Schema.
//!
//! Defines the deterministic serialization envelope for recorded LLM requests,
//! streaming token deltas (with inter-token microsecond offsets), tool side-effect
//! snapshots, and SHA-256 content-addressed canonical request digests invariant
//! to JSON object key ordering and volatile transport headers.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::observability::ids::{SpanId, TraceId};
use crate::observability::semconv::GenAiTokenUsage;

pub const VCR_FORMAT_VERSION: u32 = 1;

/// Produce a canonical JSON string with all object keys recursively sorted so SHA-256 fingerprints
/// are deterministic across hash-map randomized iteration orders.
pub fn canonicalize_json_value(value: &Value) -> String {
    fn write_canonical(val: &Value, out: &mut String) {
        match val {
            Value::Null => out.push_str("null"),
            Value::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
            Value::Number(n) => out.push_str(&n.to_string()),
            Value::String(s) => {
                if let Ok(encoded) = serde_json::to_string(s) {
                    out.push_str(&encoded);
                }
            }
            Value::Array(arr) => {
                out.push('[');
                for (i, item) in arr.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    write_canonical(item, out);
                }
                out.push(']');
            }
            Value::Object(map) => {
                let mut keys: Vec<&String> = map.keys().collect();
                keys.sort_unstable();
                out.push('{');
                for (i, k) in keys.iter().enumerate() {
                    if i > 0 {
                        out.push(',');
                    }
                    if let Ok(ek) = serde_json::to_string(k) {
                        out.push_str(&ek);
                    }
                    out.push(':');
                    write_canonical(&map[*k], out);
                }
                out.push('}');
            }
        }
    }
    let mut buf = String::new();
    write_canonical(value, &mut buf);
    buf
}

/// Compute a 64-character lowercase hex SHA-256 digest over domain-separated canonical fields.
pub fn sha256_hex(domain: &str, parts: &[&str]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(domain.as_bytes());
    hasher.update(b"\x00");
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    let digest = hasher.finalize();
    crate::observability::ids::encode_lower_hex(&digest)
}

/// Normalized chat message stored inside a VCR LLM interaction entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedChatMessage {
    pub role: String,
    pub content: String,
    pub tool_call_id: Option<String>,
    pub name: Option<String>,
}

impl RecordedChatMessage {
    pub fn new(role: impl Into<String>, content: impl Into<String>) -> Self {
        Self {
            role: role.into(),
            content: content.into(),
            tool_call_id: None,
            name: None,
        }
    }
}

/// Single streamed delta chunk emitted during an SSE / WebSocket LLM completion.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedStreamChunk {
    pub chunk_index: u32,
    /// Relative offset in microseconds from request start (`chunk_index == 0` captures TTFT).
    pub offset_micros: u64,
    pub text_delta: String,
    pub reasoning_delta: Option<String>,
    pub tool_call_delta_json: Option<String>,
    pub finish_reason: Option<String>,
}

/// Request/response envelope for a recorded LLM completion or embeddings interaction.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RecordedLlmInteraction {
    pub provider: String,
    pub model: String,
    pub temperature_milli: Option<i32>,
    pub max_tokens: Option<u64>,
    pub messages: Vec<RecordedChatMessage>,
    pub tool_schemas_canonical_json: String,
    pub request_fingerprint: String,
    pub response_id: Option<String>,
    pub stream_chunks: Vec<RecordedStreamChunk>,
    pub assembled_output_text: String,
    pub tool_calls_json: Vec<String>,
    pub finish_reason: String,
    pub usage: GenAiTokenUsage,
    pub duration_micros: u64,
    pub error_message: Option<String>,
}

impl RecordedLlmInteraction {
    /// Compute a deterministic SHA-256 request fingerprint over provider, model, messages, and sorted tool schemas.
    pub fn compute_fingerprint(
        provider: &str,
        model: &str,
        messages: &[RecordedChatMessage],
        tool_schemas_value: &Value,
    ) -> String {
        let msgs_json = serde_json::to_value(messages).unwrap_or(Value::Null);
        let canonical_msgs = canonicalize_json_value(&msgs_json);
        let canonical_tools = canonicalize_json_value(tool_schemas_value);
        sha256_hex(
            "aumn.vcr.llm_req.v1",
            &[
                &provider.trim().to_ascii_lowercase(),
                &model.trim().to_ascii_lowercase(),
                &canonical_msgs,
                &canonical_tools,
            ],
        )
    }

    pub fn ttft_micros(&self) -> Option<u64> {
        self.stream_chunks.first().map(|c| c.offset_micros)
    }
}

/// Recorded external side-effect of a tool invocation (filesystem, HTTP, shell, SQL, MCP).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedToolSideEffect {
    pub tool_name: String,
    pub tool_call_id: Option<String>,
    pub canonical_arguments_json: String,
    pub request_fingerprint: String,
    pub output_payload: String,
    pub exit_code: i32,
    pub is_error: bool,
    pub duration_micros: u64,
    pub metadata: BTreeMap<String, String>,
}

impl RecordedToolSideEffect {
    pub fn new(
        tool_name: impl Into<String>,
        tool_call_id: Option<String>,
        arguments: &Value,
        output_payload: impl Into<String>,
        exit_code: i32,
        is_error: bool,
        duration_micros: u64,
    ) -> Self {
        let tool_name = tool_name.into();
        let canonical_args = canonicalize_json_value(arguments);
        let request_fingerprint =
            sha256_hex("aumn.vcr.tool_req.v1", &[&tool_name, &canonical_args]);
        Self {
            tool_name,
            tool_call_id,
            canonical_arguments_json: canonical_args,
            request_fingerprint,
            output_payload: output_payload.into(),
            exit_code,
            is_error,
            duration_micros,
            metadata: BTreeMap::new(),
        }
    }
}

/// Recorded agent-to-agent handoff transition or state checkpoint inside a cassette.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordedStateCheckpoint {
    pub label: String,
    pub active_agent: String,
    pub handed_off_to: Option<String>,
    pub canonical_state_json: String,
    pub state_hash: String,
}

impl RecordedStateCheckpoint {
    pub fn new(
        label: impl Into<String>,
        active_agent: impl Into<String>,
        handed_off_to: Option<String>,
        state_value: &Value,
    ) -> Self {
        let label = label.into();
        let active_agent = active_agent.into();
        let canonical_state_json = canonicalize_json_value(state_value);
        let state_hash = sha256_hex(
            "aumn.vcr.checkpoint.v1",
            &[&label, &active_agent, &canonical_state_json],
        );
        Self {
            label,
            active_agent,
            handed_off_to,
            canonical_state_json,
            state_hash,
        }
    }
}

/// Polymorphic payload stored inside a single sequential `CassetteEntry`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "entry_kind", rename_all = "snake_case")]
pub enum CassettePayload {
    LlmInteraction(RecordedLlmInteraction),
    ToolSideEffect(RecordedToolSideEffect),
    StateCheckpoint(RecordedStateCheckpoint),
}

impl CassettePayload {
    pub fn request_fingerprint(&self) -> &str {
        match self {
            Self::LlmInteraction(llm) => &llm.request_fingerprint,
            Self::ToolSideEffect(tool) => &tool.request_fingerprint,
            Self::StateCheckpoint(cp) => &cp.state_hash,
        }
    }

    pub const fn kind_label(&self) -> &'static str {
        match self {
            Self::LlmInteraction(_) => "llm_interaction",
            Self::ToolSideEffect(_) => "tool_side_effect",
            Self::StateCheckpoint(_) => "state_checkpoint",
        }
    }
}

/// Hash-chained frame inside a `VcrCassette`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CassetteEntry {
    pub sequence_no: u32,
    pub timestamp_unix_nano: u64,
    pub span_id: Option<SpanId>,
    pub prev_entry_hash: String,
    pub entry_hash: String,
    pub payload: CassettePayload,
}

/// Self-contained, deterministic VCR Flight-Recorder Cassette for an agent run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct VcrCassette {
    pub format_version: u32,
    pub cassette_id: String,
    pub trace_id: TraceId,
    pub workflow_id: Option<String>,
    pub git_revision: Option<String>,
    pub rng_seed: u64,
    pub recorded_at_unix_nano: u64,
    pub tags: BTreeMap<String, String>,
    pub entries: Vec<CassetteEntry>,
    pub terminal_chain_hash: String,
}

impl VcrCassette {
    pub fn new(
        cassette_id: impl Into<String>,
        trace_id: TraceId,
        rng_seed: u64,
        recorded_at_unix_nano: u64,
    ) -> Self {
        let genesis = sha256_hex("aumn.vcr.genesis.v1", &[&trace_id.to_hex()]);
        Self {
            format_version: VCR_FORMAT_VERSION,
            cassette_id: cassette_id.into(),
            trace_id,
            workflow_id: None,
            git_revision: None,
            rng_seed,
            recorded_at_unix_nano,
            tags: BTreeMap::new(),
            entries: Vec::new(),
            terminal_chain_hash: genesis,
        }
    }

    /// Append a `CassettePayload`, chaining its SHA-256 `entry_hash` onto `terminal_chain_hash`.
    pub fn append_entry(
        &mut self,
        timestamp_unix_nano: u64,
        span_id: Option<SpanId>,
        payload: CassettePayload,
    ) -> u32 {
        let seq = u32::try_from(self.entries.len()).unwrap_or(u32::MAX);
        let prev = self.terminal_chain_hash.clone();
        let seq_str = seq.to_string();
        let ts_str = timestamp_unix_nano.to_string();
        let entry_hash = sha256_hex(
            "aumn.vcr.chain.v1",
            &[
                &prev,
                &seq_str,
                &ts_str,
                payload.kind_label(),
                payload.request_fingerprint(),
            ],
        );
        self.terminal_chain_hash = entry_hash.clone();
        self.entries.push(CassetteEntry {
            sequence_no: seq,
            timestamp_unix_nano,
            span_id,
            prev_entry_hash: prev,
            entry_hash,
            payload,
        });
        seq
    }

    /// Verify cryptographic hash-chain integrity across all entries in the cassette.
    pub fn verify_integrity(&self) -> Result<(), String> {
        let mut expected_prev = sha256_hex("aumn.vcr.genesis.v1", &[&self.trace_id.to_hex()]);
        for (idx, entry) in self.entries.iter().enumerate() {
            if entry.sequence_no as usize != idx {
                return Err(format!(
                    "sequence gap at index {idx}: found {}",
                    entry.sequence_no
                ));
            }
            if entry.prev_entry_hash != expected_prev {
                return Err(format!("broken prev_entry_hash at seq {}", entry.sequence_no));
            }
            let recomputed = sha256_hex(
                "aumn.vcr.chain.v1",
                &[
                    &expected_prev,
                    &entry.sequence_no.to_string(),
                    &entry.timestamp_unix_nano.to_string(),
                    entry.payload.kind_label(),
                    entry.payload.request_fingerprint(),
                ],
            );
            if recomputed != entry.entry_hash {
                return Err(format!("tampered entry_hash at seq {}", entry.sequence_no));
            }
            expected_prev = recomputed;
        }
        if self.terminal_chain_hash != expected_prev {
            return Err("terminal_chain_hash mismatch".to_owned());
        }
        Ok(())
    }

    pub fn to_pretty_json(&self) -> anyhow::Result<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    pub fn from_json(raw: &str) -> anyhow::Result<Self> {
        let c: Self = serde_json::from_str(raw)?;
        c.verify_integrity().map_err(|e| anyhow::anyhow!(e))?;
        Ok(c)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonical_fingerprint_is_key_order_invariant_and_hash_chain_verifies() {
        let a = json!({"b": 1, "a": {"y": true, "x": [3, 2]}});
        let b = json!({"a": {"x": [3, 2], "y": true}, "b": 1});
        assert_eq!(canonicalize_json_value(&a), canonicalize_json_value(&b));

        let mut cassette = VcrCassette::new("cas-1", TraceId::from_u128(99), 42, 1_000_000);
        let side_effect = RecordedToolSideEffect::new(
            "read_file",
            Some("call-1".to_owned()),
            &a,
            "file contents",
            0,
            false,
            450,
        );
        cassette.append_entry(1_000_500, Some(SpanId::from_u64(1)), CassettePayload::ToolSideEffect(side_effect));
        assert!(cassette.verify_integrity().is_ok());

        cassette.entries[0].entry_hash = "00".repeat(32);
        assert!(cassette.verify_integrity().is_err());
    }
}
