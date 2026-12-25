use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::str::FromStr;
use std::time::{SystemTime, UNIX_EPOCH};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::workflow_graph::error::{ChannelError, TopologyError, WorkflowError, WorkflowResult};

/// Sentinel virtual start vertex present in every compiled `StateGraph`.
pub const START_NODE: &str = "__start__";
/// Sentinel virtual terminal vertex present in every compiled `StateGraph`.
pub const END_NODE: &str = "__end__";
/// Maximum allowed identifier character length for nodes, workflows, and channels.
pub const MAX_IDENTIFIER_LEN: usize = 128;

fn validate_identifier(kind: &'static str, raw: &str, allow_sentinels: bool) -> Result<(), TopologyError> {
    if raw.is_empty() {
        return Err(TopologyError::InvalidIdentifier {
            kind: kind.to_owned(),
            value: raw.to_owned(),
            reason: "identifier must not be empty".to_owned(),
        });
    }
    if raw.len() > MAX_IDENTIFIER_LEN {
        return Err(TopologyError::InvalidIdentifier {
            kind: kind.to_owned(),
            value: raw.to_owned(),
            reason: format!("length {} exceeds maximum {}", raw.len(), MAX_IDENTIFIER_LEN),
        });
    }
    if allow_sentinels && (raw == START_NODE || raw == END_NODE) {
        return Ok(());
    }
    if raw.starts_with("__") && raw.ends_with("__") {
        return Err(TopologyError::InvalidIdentifier {
            kind: kind.to_owned(),
            value: raw.to_owned(),
            reason: "double-underscore `__*__` names are reserved for engine sentinels".to_owned(),
        });
    }
    let valid_chars = raw
        .chars()
        .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '-' | '.' | ':'));
    if !valid_chars {
        return Err(TopologyError::InvalidIdentifier {
            kind: kind.to_owned(),
            value: raw.to_owned(),
            reason: "only ASCII alphanumeric, '_', '-', '.', and ':' characters are permitted".to_owned(),
        });
    }
    Ok(())
}

/// Validated workflow graph definition identifier.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WorkflowId(String);

impl WorkflowId {
    pub fn new(raw: impl Into<String>) -> WorkflowResult<Self> {
        let s = raw.into();
        validate_identifier("workflow_id", &s, false)?;
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for WorkflowId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for WorkflowId {
    type Err = WorkflowError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::new(s)
    }
}

/// Unique workflow execution run identifier (UUIDv7 sortable by default).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RunId(String);

impl RunId {
    pub fn generate() -> Self {
        Self(format!("run_{}", Uuid::now_v7().simple()))
    }

    pub fn new(raw: impl Into<String>) -> WorkflowResult<Self> {
        let s = raw.into();
        validate_identifier("run_id", &s, false)?;
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl Default for RunId {
    fn default() -> Self {
        Self::generate()
    }
}

impl fmt::Display for RunId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Validated graph vertex identifier (either user node or `__start__` / `__end__`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct NodeId(String);

impl NodeId {
    /// Creates a user-executable `NodeId`, rejecting `__start__`, `__end__`, and `__*__`.
    pub fn user(raw: impl Into<String>) -> WorkflowResult<Self> {
        let s = raw.into();
        if s == START_NODE || s == END_NODE {
            return Err(TopologyError::ReservedNodeId { node_id: s }.into());
        }
        validate_identifier("node_id", &s, false)?;
        Ok(Self(s))
    }

    /// Creates an endpoint `NodeId`, allowing `__start__` and `__end__`.
    pub fn endpoint(raw: impl Into<String>) -> WorkflowResult<Self> {
        let s = raw.into();
        validate_identifier("node_id", &s, true)?;
        Ok(Self(s))
    }

    pub fn start() -> Self {
        Self(START_NODE.to_owned())
    }

    pub fn end() -> Self {
        Self(END_NODE.to_owned())
    }

    pub fn is_start(&self) -> bool {
        self.0 == START_NODE
    }

    pub fn is_end(&self) -> bool {
        self.0 == END_NODE
    }

    pub fn is_sentinel(&self) -> bool {
        self.is_start() || self.is_end()
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for NodeId {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Validated typed state channel key.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChannelKey(String);

impl ChannelKey {
    pub fn new(raw: impl Into<String>) -> WorkflowResult<Self> {
        let s = raw.into();
        validate_identifier("channel_key", &s, false)?;
        Ok(Self(s))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ChannelKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<str> for ChannelKey {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

/// Monotonic Pregel BSP superstep index (0-based).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SuperstepIndex(pub u64);

impl SuperstepIndex {
    pub const ZERO: Self = Self(0);

    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    pub fn as_u64(self) -> u64 {
        self.0
    }
}

impl fmt::Display for SuperstepIndex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Monotonic state commit version incremented after each committed superstep or manual patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StateVersion(pub u64);

impl StateVersion {
    pub fn next(self) -> Self {
        Self(self.0.saturating_add(1))
    }

    pub fn as_u64(self) -> u64 {
        self.0
    }
}

/// Deterministic SHA-256 cryptographic digest of canonicalized workflow state.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct StateFingerprint(String);

impl StateFingerprint {
    /// Computes a canonical SHA-256 hex digest over an ordered channel-to-JSON map.
    /// Nested JSON object keys are recursively sorted by `canonicalize_json` so
    /// semantically identical maps produce bit-for-bit identical digests.
    pub fn compute(channels: &BTreeMap<ChannelKey, Value>) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(b"aumn-workflow-state-v1\0");
        for (key, val) in channels {
            hasher.update(key.as_str().as_bytes());
            hasher.update(b"=");
            let canonical = canonicalize_json(val);
            let encoded = serde_json::to_vec(&canonical).unwrap_or_default();
            hasher.update(&encoded);
            hasher.update(b"\n");
        }
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(64);
        for byte in digest {
            use fmt::Write as _;
            let _ = write!(&mut hex, "{byte:02x}");
        }
        Self(hex)
    }

    pub fn from_hex_unchecked(hex: impl Into<String>) -> Self {
        Self(hex.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn short(&self) -> &str {
        &self.0[..self.0.len().min(12)]
    }
}

impl fmt::Display for StateFingerprint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Recursively converts a `serde_json::Value` into canonical key-sorted form.
/// Note that `serde_json::Map` without `preserve_order` is already backed by `BTreeMap`,
/// and rebuilding recursively guarantees deterministic serialization across nested values.
pub fn canonicalize_json(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut sorted: BTreeMap<&str, Value> = BTreeMap::new();
            for (k, v) in map {
                sorted.insert(k.as_str(), canonicalize_json(v));
            }
            let mut out = Map::with_capacity(sorted.len());
            for (k, v) in sorted {
                out.insert(k.to_owned(), v);
            }
            Value::Object(out)
        }
        Value::Array(items) => Value::Array(items.iter().map(canonicalize_json).collect()),
        other => other.clone(),
    }
}

/// Returns current wall-clock epoch milliseconds safely.
pub fn current_epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

/// Single channel mutation emitted by a node during a superstep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelWrite {
    pub channel: ChannelKey,
    pub writer: NodeId,
    pub value: Value,
    pub superstep: SuperstepIndex,
}

impl ChannelWrite {
    pub fn new(
        channel: ChannelKey,
        writer: NodeId,
        value: Value,
        superstep: SuperstepIndex,
    ) -> Self {
        Self {
            channel,
            writer,
            value,
            superstep,
        }
    }
}

/// Collection of channel updates emitted by a single node invocation.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct StatePatch {
    pub updates: BTreeMap<ChannelKey, Value>,
}

impl StatePatch {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn set<T: Serialize>(
        mut self,
        channel: impl Into<String>,
        value: T,
    ) -> WorkflowResult<Self> {
        let key = ChannelKey::new(channel)?;
        let json = serde_json::to_value(value)?;
        self.updates.insert(key, json);
        Ok(self)
    }

    pub fn insert_raw(&mut self, channel: ChannelKey, value: Value) {
        self.updates.insert(channel, value);
    }

    pub fn is_empty(&self) -> bool {
        self.updates.is_empty()
    }

    pub fn len(&self) -> usize {
        self.updates.len()
    }

    pub fn merge_from(&mut self, other: StatePatch) {
        for (k, v) in other.updates {
            self.updates.insert(k, v);
        }
    }

    pub fn into_channel_writes(
        self,
        writer: &NodeId,
        superstep: SuperstepIndex,
    ) -> Vec<ChannelWrite> {
        self.updates
            .into_iter()
            .map(|(ch, val)| ChannelWrite::new(ch, writer.clone(), val, superstep))
            .collect()
    }
}

/// Operational metadata attached to a registered graph node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NodeMetadata {
    pub description: Option<String>,
    /// Execution priority within a superstep (higher runs earlier when concurrency-bounded).
    pub priority: i32,
    /// Marks whether re-executing the node with identical inputs is side-effect free.
    pub idempotent: bool,
    /// Optional mutual-exclusion / bulkhead group tag.
    pub concurrency_group: Option<String>,
    /// Nominal compute cost micro-units charged to the workflow budget per invocation.
    pub estimated_cost_micros: u64,
    /// Arbitrary searchable classification tags (e.g. "llm", "tool", "human_gate").
    pub tags: BTreeSet<String>,
}

impl Default for NodeMetadata {
    fn default() -> Self {
        Self {
            description: None,
            priority: 0,
            idempotent: true,
            concurrency_group: None,
            estimated_cost_micros: 0,
            tags: BTreeSet::new(),
        }
    }
}

impl NodeMetadata {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }

    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent = idempotent;
        self
    }

    pub fn with_concurrency_group(mut self, group: impl Into<String>) -> Self {
        self.concurrency_group = Some(group.into());
        self
    }

    pub fn with_estimated_cost_micros(mut self, micros: u64) -> Self {
        self.estimated_cost_micros = micros;
        self
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.insert(tag.into());
        self
    }
}

/// High-level lifecycle status of a workflow run.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Pending,
    Running,
    Interrupted,
    Completed,
    Cancelled,
    TimedOut,
    Failed,
}

impl RunStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Cancelled | Self::TimedOut | Self::Failed
        )
    }
}

/// Telemetry recorded for a single node execution inside a superstep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NodeExecutionMetric {
    pub node_id: NodeId,
    pub superstep: SuperstepIndex,
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub channels_written: Vec<ChannelKey>,
    pub tokens_consumed: u64,
    pub cost_micros_consumed: u64,
    pub succeeded: bool,
    pub error_message: Option<String>,
}

/// Aggregated metrics for one completed BSP superstep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SuperstepMetrics {
    pub superstep: SuperstepIndex,
    pub active_nodes: Vec<NodeId>,
    pub next_frontier: Vec<NodeId>,
    pub duration_ms: u64,
    pub writes_committed: usize,
    pub state_version: StateVersion,
    pub state_fingerprint: StateFingerprint,
    pub node_metrics: Vec<NodeExecutionMetric>,
}

/// Trait bridging strongly-typed user state structs `S` and channel-keyed maps.
/// Automatically implemented for any `S: Serialize + DeserializeOwned + Clone + Send + Sync + 'static`
/// that serializes to a JSON Object (or raw `serde_json::Value`).
pub trait TypedState: Clone + Send + Sync + 'static {
    /// Extracts top-level fields of `self` into channel key/value entries.
    fn to_channel_map(&self) -> WorkflowResult<BTreeMap<ChannelKey, Value>>;

    /// Reconstructs `Self` from the consolidated channel key/value store.
    fn from_channel_map(channels: &BTreeMap<ChannelKey, Value>) -> WorkflowResult<Self>;

    /// Computes minimal field-level `StatePatch` between `before` and `after` snapshots.
    fn diff_patch(before: &Self, after: &Self) -> WorkflowResult<StatePatch> {
        let prev = before.to_channel_map()?;
        let next = after.to_channel_map()?;
        let mut patch = StatePatch::new();
        for (key, next_val) in next {
            let changed = match prev.get(&key) {
                Some(prev_val) => prev_val != &next_val,
                None => true,
            };
            if changed {
                patch.insert_raw(key, next_val);
            }
        }
        Ok(patch)
    }
}

impl<S> TypedState for S
where
    S: Serialize + DeserializeOwned + Clone + Send + Sync + 'static,
{
    fn to_channel_map(&self) -> WorkflowResult<BTreeMap<ChannelKey, Value>> {
        let serialized = serde_json::to_value(self)?;
        match serialized {
            Value::Object(obj) => {
                let mut map = BTreeMap::new();
                for (k, v) in obj {
                    let key = ChannelKey::new(k)?;
                    map.insert(key, v);
                }
                Ok(map)
            }
            other => {
                let mut map = BTreeMap::new();
                map.insert(ChannelKey::new("value")?, other);
                Ok(map)
            }
        }
    }

    fn from_channel_map(channels: &BTreeMap<ChannelKey, Value>) -> WorkflowResult<Self> {
        let mut obj = Map::with_capacity(channels.len());
        for (k, v) in channels {
            obj.insert(k.as_str().to_owned(), v.clone());
        }
        let object_val = Value::Object(obj);
        match serde_json::from_value::<Self>(object_val) {
            Ok(typed) => Ok(typed),
            Err(primary_err) => {
                if channels.len() == 1
                    && let Some((k, single)) = channels.iter().next()
                    && k.as_str() == "value"
                    && let Ok(fallback) = serde_json::from_value::<Self>(single.clone())
                {
                    return Ok(fallback);
                }
                Err(ChannelError::ProjectionFailed {
                    reason: primary_err.to_string(),
                }
                .into())
            }
        }
    }
}
