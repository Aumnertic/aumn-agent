//! Multi-part A2A `Message`, `Part` (`text`, `file`, `data`), `Artifact`, and incremental
//! streaming `ArtifactAssembler`.

use std::collections::BTreeMap;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::a2a_swarm::error::{A2aError, A2aResult};

/// Conversational participant role in A2A messages (`user` or `agent`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MessageRole {
    /// Client or delegating orchestrator sending instructions/input.
    User,
    /// Remote A2A agent emitting responses, questions, or status explanations.
    Agent,
}

impl MessageRole {
    /// Wire string representation (`"user"` or `"agent"`).
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Agent => "agent",
        }
    }
}

/// File payload inside a [`Part::File`], carrying either inline base64 `bytes` or a remote `uri`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FileContent {
    /// Optional filename hint (e.g., `"patch.diff"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional MIME media type (e.g., `"application/pdf"`, `"text/x-diff"`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mime_type: Option<String>,
    /// Base64-encoded inline binary content (mutually exclusive with `uri`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<String>,
    /// External URI pointing to the file content (mutually exclusive with `bytes`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub uri: Option<String>,
}

impl FileContent {
    /// Creates inline base64-encoded [`FileContent`] from raw bytes.
    pub fn from_bytes(
        raw: &[u8],
        name: Option<String>,
        mime_type: Option<String>,
    ) -> Self {
        Self {
            name,
            mime_type,
            bytes: Some(BASE64_STD.encode(raw)),
            uri: None,
        }
    }

    /// Creates URI-referenced [`FileContent`].
    pub fn from_uri(
        uri: impl Into<String>,
        name: Option<String>,
        mime_type: Option<String>,
    ) -> Self {
        Self {
            name,
            mime_type,
            bytes: None,
            uri: Some(uri.into()),
        }
    }

    /// Validates that exactly one of `bytes` or `uri` is populated and base64 decodes cleanly.
    pub fn validate(&self) -> A2aResult<()> {
        match (&self.bytes, &self.uri) {
            (Some(b64), None) => {
                BASE64_STD.decode(b64).map_err(|err| {
                    A2aError::InvalidParams(format!("file part `bytes` is invalid base64: {err}"))
                })?;
                Ok(())
            }
            (None, Some(uri)) => {
                if uri.trim().is_empty() {
                    return Err(A2aError::InvalidParams(
                        "file part `uri` must not be empty".to_owned(),
                    ));
                }
                Ok(())
            }
            (Some(_), Some(_)) => Err(A2aError::InvalidParams(
                "file part cannot specify both inline `bytes` and `uri`".to_owned(),
            )),
            (None, None) => Err(A2aError::InvalidParams(
                "file part must specify either inline `bytes` or `uri`".to_owned(),
            )),
        }
    }

    /// Decodes inline base64 bytes if present.
    pub fn decode_inline_bytes(&self) -> A2aResult<Option<Vec<u8>>> {
        let Some(b64) = &self.bytes else {
            return Ok(None);
        };
        let raw = BASE64_STD.decode(b64).map_err(|err| {
            A2aError::InvalidParams(format!("failed to decode inline file base64: {err}"))
        })?;
        Ok(Some(raw))
    }
}

/// Polymorphic content unit inside a [`Message`] or [`Artifact`], discriminated by `kind` / `type`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "lowercase")]
pub enum Part {
    /// UTF-8 plain or markdown text segment.
    Text {
        /// Text content.
        text: String,
        /// Optional part-level extension metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<Map<String, Value>>,
    },
    /// Binary or URI-referenced file attachment.
    File {
        /// File descriptor and content.
        file: FileContent,
        /// Optional part-level extension metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<Map<String, Value>>,
    },
    /// Structured JSON object payload for machine-to-machine data exchange.
    Data {
        /// Structured JSON key-value map.
        data: Map<String, Value>,
        /// Optional part-level extension metadata.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        metadata: Option<Map<String, Value>>,
    },
}

impl Part {
    /// Creates a plain [`Part::Text`] without extra metadata.
    pub fn text(content: impl Into<String>) -> Self {
        Self::Text {
            text: content.into(),
            metadata: None,
        }
    }

    /// Creates a [`Part::File`] from a [`FileContent`] descriptor.
    pub fn file(file: FileContent) -> Self {
        Self::File {
            file,
            metadata: None,
        }
    }

    /// Creates a [`Part::Data`] from any serializable Rust value (must serialize to a JSON object).
    pub fn data_from<T: Serialize>(value: &T) -> A2aResult<Self> {
        let json_val = serde_json::to_value(value)?;
        match json_val {
            Value::Object(map) => Ok(Self::Data {
                data: map,
                metadata: None,
            }),
            _ => Err(A2aError::InvalidParams(
                "A2A DataPart payload must serialize to a JSON object".to_owned(),
            )),
        }
    }

    /// Creates a [`Part::Data`] directly from a `serde_json::Map`.
    pub fn data_map(map: Map<String, Value>) -> Self {
        Self::Data {
            data: map,
            metadata: None,
        }
    }

    /// Inferred MIME content type of this part for capability checking.
    pub fn inferred_mime_type(&self) -> &str {
        match self {
            Self::Text { .. } => "text/plain",
            Self::File { file, .. } => file
                .mime_type
                .as_deref()
                .unwrap_or("application/octet-stream"),
            Self::Data { .. } => "application/json",
        }
    }

    /// Returns the text slice if this part is [`Part::Text`].
    pub fn as_text(&self) -> Option<&str> {
        match self {
            Self::Text { text, .. } => Some(text.as_str()),
            _ => None,
        }
    }

    /// Validates part integrity (e.g., valid base64 or URI in file parts).
    pub fn validate(&self) -> A2aResult<()> {
        if let Self::File { file, .. } = self {
            file.validate()?;
        }
        Ok(())
    }
}

/// Multi-part conversational turn exchanged between an A2A client and agent.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Message {
    /// Unique identifier for this message turn.
    #[serde(default = "new_uuid_string")]
    pub message_id: String,
    /// Sender role (`user` or `agent`).
    pub role: MessageRole,
    /// Ordered sequence of content parts (must contain at least one part).
    pub parts: Vec<Part>,
    /// Optional task ID binding this message to an existing task.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub task_id: Option<String>,
    /// Optional multi-turn session / thread context ID grouping related tasks.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_id: Option<String>,
    /// Optional prior task IDs referenced for cross-task continuity.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub reference_task_ids: Vec<String>,
    /// Optional arbitrary extension metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

fn new_uuid_string() -> String {
    Uuid::new_v4().to_string()
}

impl Message {
    /// Constructs a new user text message with a fresh `message_id`.
    pub fn user_text(text: impl Into<String>) -> Self {
        Self {
            message_id: new_uuid_string(),
            role: MessageRole::User,
            parts: vec![Part::text(text)],
            task_id: None,
            context_id: None,
            reference_task_ids: Vec::new(),
            metadata: None,
        }
    }

    /// Constructs a new agent text message with a fresh `message_id`.
    pub fn agent_text(text: impl Into<String>) -> Self {
        Self {
            message_id: new_uuid_string(),
            role: MessageRole::Agent,
            parts: vec![Part::text(text)],
            task_id: None,
            context_id: None,
            reference_task_ids: Vec::new(),
            metadata: None,
        }
    }

    /// Constructs a multi-part message for the specified role.
    pub fn with_parts(role: MessageRole, parts: Vec<Part>) -> Self {
        Self {
            message_id: new_uuid_string(),
            role,
            parts,
            task_id: None,
            context_id: None,
            reference_task_ids: Vec::new(),
            metadata: None,
        }
    }

    /// Attaches a `task_id` and optional `context_id` to this message.
    pub fn bind_task(mut self, task_id: impl Into<String>, context_id: Option<String>) -> Self {
        self.task_id = Some(task_id.into());
        if context_id.is_some() {
            self.context_id = context_id;
        }
        self
    }

    /// Concatenates all [`Part::Text`] segments in order, separated by newlines.
    pub fn combined_text(&self) -> String {
        let mut buf = String::new();
        for part in &self.parts {
            if let Some(t) = part.as_text() {
                if !buf.is_empty() {
                    buf.push('\n');
                }
                buf.push_str(t);
            }
        }
        buf
    }

    /// Validates that the message contains at least one part and all parts are valid.
    pub fn validate(&self) -> A2aResult<()> {
        if self.message_id.trim().is_empty() {
            return Err(A2aError::InvalidParams(
                "message `messageId` must not be empty".to_owned(),
            ));
        }
        if self.parts.is_empty() {
            return Err(A2aError::InvalidParams(
                "message `parts` must contain at least one element".to_owned(),
            ));
        }
        for part in &self.parts {
            part.validate()?;
        }
        Ok(())
    }
}

/// Deliverable output artifact produced by an A2A task (code file, report, structured dataset).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Artifact {
    /// Stable identifier of this artifact within the owning task.
    #[serde(default = "new_uuid_string")]
    pub artifact_id: String,
    /// Optional human-readable artifact title.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional explanation of the artifact contents.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Content parts making up the artifact (or the current chunk during streaming).
    pub parts: Vec<Part>,
    /// Zero-based positional slot of this artifact within the task's artifact list.
    #[serde(default)]
    pub index: usize,
    /// When streamed via `TaskArtifactUpdateEvent`, `true` appends `parts` to the existing
    /// artifact at `artifact_id`/`index` rather than replacing it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub append: Option<bool>,
    /// When streamed, `true` signals that no further chunks will follow for this artifact.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub last_chunk: Option<bool>,
    /// Optional structured extension metadata.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Map<String, Value>>,
}

impl Artifact {
    /// Creates a complete single-shot text [`Artifact`].
    pub fn text(name: impl Into<String>, content: impl Into<String>, index: usize) -> Self {
        Self {
            artifact_id: new_uuid_string(),
            name: Some(name.into()),
            description: None,
            parts: vec![Part::text(content)],
            index,
            append: Some(false),
            last_chunk: Some(true),
            metadata: None,
        }
    }

    /// Creates a streaming chunk descriptor for incremental `TaskArtifactUpdateEvent` emission.
    pub fn stream_chunk(
        artifact_id: impl Into<String>,
        name: Option<String>,
        index: usize,
        parts: Vec<Part>,
        append: bool,
        last_chunk: bool,
    ) -> Self {
        Self {
            artifact_id: artifact_id.into(),
            name,
            description: None,
            parts,
            index,
            append: Some(append),
            last_chunk: Some(last_chunk),
            metadata: None,
        }
    }

    /// Concatenates all text parts in this artifact without inserting extra separators,
    /// preserving exact byte continuity across streamed chunks.
    pub fn concatenated_text(&self) -> String {
        let mut out = String::new();
        for part in &self.parts {
            if let Some(t) = part.as_text() {
                out.push_str(t);
            }
        }
        out
    }

    /// Computes a deterministic SHA-256 hex digest across all parts of this artifact.
    pub fn content_sha256_hex(&self) -> String {
        let mut hasher = Sha256::new();
        for part in &self.parts {
            match part {
                Part::Text { text, .. } => {
                    hasher.update(b"text:");
                    hasher.update(text.as_bytes());
                }
                Part::File { file, .. } => {
                    hasher.update(b"file:");
                    if let Some(b) = &file.bytes {
                        hasher.update(b.as_bytes());
                    }
                    if let Some(u) = &file.uri {
                        hasher.update(u.as_bytes());
                    }
                }
                Part::Data { data, .. } => {
                    hasher.update(b"data:");
                    if let Ok(encoded) = serde_json::to_vec(data) {
                        hasher.update(&encoded);
                    }
                }
            }
            hasher.update(b"\0");
        }
        format!("{:x}", hasher.finalize())
    }

    /// Validates all parts inside the artifact.
    pub fn validate(&self) -> A2aResult<()> {
        if self.artifact_id.trim().is_empty() {
            return Err(A2aError::InvalidParams(
                "artifact `artifactId` must not be empty".to_owned(),
            ));
        }
        for part in &self.parts {
            part.validate()?;
        }
        Ok(())
    }
}

/// Stateful reassembler for streamed A2A artifact update chunks (`append` + `last_chunk`).
///
/// Adjacent `Part::Text` chunks without distinct metadata are coalesced cleanly so streamed
/// token deltas materialize into compact final [`Artifact`] objects.
#[derive(Debug, Clone, Default)]
pub struct ArtifactAssembler {
    by_index: BTreeMap<usize, AssembledSlot>,
}

#[derive(Debug, Clone)]
struct AssembledSlot {
    artifact: Artifact,
    completed: bool,
    chunks_applied: usize,
}

impl ArtifactAssembler {
    /// Creates an empty [`ArtifactAssembler`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Applies an incoming [`Artifact`] update chunk (either overwriting or appending).
    pub fn apply_chunk(&mut self, mut chunk: Artifact) -> A2aResult<&Artifact> {
        chunk.validate()?;
        let index = chunk.index;
        let append = chunk.append.unwrap_or(false);
        let is_last = chunk.last_chunk.unwrap_or(false);

        if append {
            let Some(slot) = self.by_index.get_mut(&index) else {
                return Err(A2aError::InvalidAgentResponse(format!(
                    "received append=true chunk for uninitialized artifact index {index}"
                )));
            };
            if slot.completed {
                return Err(A2aError::InvalidAgentResponse(format!(
                    "received trailing chunk after lastChunk=true for artifact index {index}"
                )));
            }
            if slot.artifact.name.is_none() && chunk.name.is_some() {
                slot.artifact.name = chunk.name;
            }
            if slot.artifact.description.is_none() && chunk.description.is_some() {
                slot.artifact.description = chunk.description;
            }
            for incoming_part in chunk.parts {
                coalesce_or_push_part(&mut slot.artifact.parts, incoming_part);
            }
            if let Some(meta) = chunk.metadata {
                let target = slot.artifact.metadata.get_or_insert_with(Map::new);
                for (k, v) in meta {
                    target.insert(k, v);
                }
            }
            slot.artifact.last_chunk = Some(is_last);
            slot.artifact.append = Some(false);
            slot.completed = is_last;
            slot.chunks_applied += 1;
        } else {
            chunk.append = Some(false);
            chunk.last_chunk = Some(is_last);
            self.by_index.insert(
                index,
                AssembledSlot {
                    artifact: chunk,
                    completed: is_last,
                    chunks_applied: 1,
                },
            );
        }

        Ok(&self.by_index.get(&index).expect("slot just inserted").artifact)
    }

    /// Returns true if all tracked artifacts have observed `last_chunk == true`.
    pub fn all_completed(&self) -> bool {
        self.by_index.values().all(|slot| slot.completed)
    }

    /// Number of chunks applied to a given artifact index.
    pub fn chunk_count(&self, index: usize) -> usize {
        self.by_index
            .get(&index)
            .map_or(0, |slot| slot.chunks_applied)
    }

    /// Snapshots the currently materialized artifacts ordered by `index`.
    pub fn snapshot(&self) -> Vec<Artifact> {
        self.by_index
            .values()
            .map(|slot| slot.artifact.clone())
            .collect()
    }

    /// Consumes the assembler and returns finalized artifacts in `index` order.
    pub fn into_artifacts(self) -> Vec<Artifact> {
        self.by_index
            .into_values()
            .map(|slot| slot.artifact)
            .collect()
    }
}

fn coalesce_or_push_part(existing: &mut Vec<Part>, incoming: Part) {
    if let (
        Some(Part::Text {
            text: prev_text,
            metadata: None,
        }),
        Part::Text {
            text: delta,
            metadata: None,
        },
    ) = (existing.last_mut(), &incoming)
    {
        prev_text.push_str(delta);
        return;
    }
    existing.push(incoming);
}
