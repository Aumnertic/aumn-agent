use std::collections::{BTreeSet, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::workflow_graph::error::{ChannelError, WorkflowResult};
use crate::workflow_graph::types::{
    ChannelKey, ChannelWrite, NodeId, SuperstepIndex, canonicalize_json,
};

/// Discriminator describing the reduction semantics of a state channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChannelKind {
    LastValue,
    AppendList,
    MergeMap,
    TopicChannel,
    EphemeralBarrier,
    BinaryReducer,
}

impl fmt::Display for ChannelKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let name = match self {
            Self::LastValue => "last_value",
            Self::AppendList => "append_list",
            Self::MergeMap => "merge_map",
            Self::TopicChannel => "topic_channel",
            Self::EphemeralBarrier => "ephemeral_barrier",
            Self::BinaryReducer => "binary_reducer",
        };
        f.write_str(name)
    }
}

fn deserialize_optional_json_value<'de, D>(deserializer: D) -> Result<Option<Value>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    Value::deserialize(deserializer).map(Some)
}

/// Serializable envelope capturing complete internal state of any channel for durable checkpoints.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelCheckpointEnvelope {
    pub key: ChannelKey,
    pub kind: ChannelKind,
    #[serde(
        default,
        skip_serializing_if = "Option::is_none",
        deserialize_with = "deserialize_optional_json_value"
    )]
    pub value: Option<Value>,
    pub updated_at_superstep: Option<SuperstepIndex>,
    pub last_writer: Option<NodeId>,
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub internal_meta: Value,
}

/// Core Pregel/LangGraph state channel interface.
pub trait StateChannel: Send + Sync + fmt::Debug {
    fn key(&self) -> &ChannelKey;
    fn kind(&self) -> ChannelKind;

    /// Whether the channel currently holds an observable value for downstream readers.
    fn is_available(&self) -> bool;

    /// Reads the consolidated channel value visible during the current superstep.
    fn read_value(&self) -> Option<Value>;

    /// Applies all writes targeting this channel during `superstep` (sorted by writer `NodeId`).
    /// Returns `Ok(true)` if the observable channel state mutated.
    fn apply_writes(
        &mut self,
        superstep: SuperstepIndex,
        writes: &[ChannelWrite],
    ) -> WorkflowResult<bool>;

    /// Lifecycle hook invoked at the end of `superstep` (even if zero writes targeted this channel)
    /// so ephemeral barriers and sliding-window topic channels can expire stale state.
    fn on_superstep_end(&mut self, _superstep: SuperstepIndex) -> bool {
        false
    }

    /// Directly seeds an initial or manual value into the channel prior to execution.
    fn seed_value(&mut self, value: Value) -> WorkflowResult<()>;

    /// Exports internal channel state for checkpoint persistence or atomic rollback.
    fn export_checkpoint(&self) -> ChannelCheckpointEnvelope;

    /// Restores internal channel state from a checkpoint envelope.
    fn import_checkpoint(&mut self, envelope: &ChannelCheckpointEnvelope) -> WorkflowResult<()>;

    /// Resets channel back to its uninitialized default state.
    fn reset(&mut self);

    /// For barrier channels, returns the required upstream producer set.
    fn expected_barrier_producers(&self) -> Option<&BTreeSet<NodeId>> {
        None
    }

    /// Clone into a boxed trait object to support copy-on-write atomic superstep staging.
    fn clone_box(&self) -> Box<dyn StateChannel>;
}

impl Clone for Box<dyn StateChannel> {
    fn clone(&self) -> Self {
        self.clone_box()
    }
}

/// Conflict resolution policy when multiple concurrent nodes write to a `LastValueChannel`
/// in the same BSP superstep.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LastValueConflictPolicy {
    /// Strict LangGraph default: fail the superstep if >1 node writes in the same superstep.
    #[default]
    RejectConcurrentWrites,
    /// Deterministically keep the write from the lexicographically greatest `NodeId`.
    LastWriterWins,
    /// Deterministically keep the write from the lexicographically smallest `NodeId`.
    FirstWriterWins,
}

/// Single-slot register channel holding the most recent value written.
#[derive(Debug, Clone)]
pub struct LastValueChannel {
    key: ChannelKey,
    value: Option<Value>,
    default_value: Option<Value>,
    conflict_policy: LastValueConflictPolicy,
    last_writer: Option<NodeId>,
    updated_at: Option<SuperstepIndex>,
}

impl LastValueChannel {
    pub fn new(key: ChannelKey) -> Self {
        Self {
            key,
            value: None,
            default_value: None,
            conflict_policy: LastValueConflictPolicy::RejectConcurrentWrites,
            last_writer: None,
            updated_at: None,
        }
    }

    pub fn with_default(mut self, default_val: Value) -> Self {
        self.value = Some(default_val.clone());
        self.default_value = Some(default_val);
        self
    }

    pub fn with_conflict_policy(mut self, policy: LastValueConflictPolicy) -> Self {
        self.conflict_policy = policy;
        self
    }

    pub fn last_writer(&self) -> Option<&NodeId> {
        self.last_writer.as_ref()
    }

    pub fn updated_at(&self) -> Option<SuperstepIndex> {
        self.updated_at
    }
}

impl StateChannel for LastValueChannel {
    fn key(&self) -> &ChannelKey {
        &self.key
    }

    fn kind(&self) -> ChannelKind {
        ChannelKind::LastValue
    }

    fn is_available(&self) -> bool {
        self.value.is_some()
    }

    fn read_value(&self) -> Option<Value> {
        self.value.clone()
    }

    fn apply_writes(
        &mut self,
        superstep: SuperstepIndex,
        writes: &[ChannelWrite],
    ) -> WorkflowResult<bool> {
        if writes.is_empty() {
            return Ok(false);
        }
        let chosen = if writes.len() == 1 {
            &writes[0]
        } else {
            match self.conflict_policy {
                LastValueConflictPolicy::RejectConcurrentWrites => {
                    return Err(ChannelError::ConcurrentWriteConflict {
                        channel: self.key.as_str().to_owned(),
                        superstep: superstep.as_u64(),
                        writer_count: writes.len(),
                        writers: writes.iter().map(|w| w.writer.as_str().to_owned()).collect(),
                    }
                    .into());
                }
                LastValueConflictPolicy::LastWriterWins => writes
                    .iter()
                    .max_by(|a, b| a.writer.cmp(&b.writer))
                    .unwrap_or(&writes[0]),
                LastValueConflictPolicy::FirstWriterWins => writes
                    .iter()
                    .min_by(|a, b| a.writer.cmp(&b.writer))
                    .unwrap_or(&writes[0]),
            }
        };

        let changed = self.value.as_ref() != Some(&chosen.value);
        self.value = Some(chosen.value.clone());
        self.last_writer = Some(chosen.writer.clone());
        self.updated_at = Some(superstep);
        Ok(changed)
    }

    fn seed_value(&mut self, value: Value) -> WorkflowResult<()> {
        self.value = Some(value);
        Ok(())
    }

    fn export_checkpoint(&self) -> ChannelCheckpointEnvelope {
        ChannelCheckpointEnvelope {
            key: self.key.clone(),
            kind: ChannelKind::LastValue,
            value: self.value.clone(),
            updated_at_superstep: self.updated_at,
            last_writer: self.last_writer.clone(),
            internal_meta: Value::Null,
        }
    }

    fn import_checkpoint(&mut self, envelope: &ChannelCheckpointEnvelope) -> WorkflowResult<()> {
        self.value = envelope.value.clone();
        self.updated_at = envelope.updated_at_superstep;
        self.last_writer = envelope.last_writer.clone();
        Ok(())
    }

    fn reset(&mut self) {
        self.value = self.default_value.clone();
        self.last_writer = None;
        self.updated_at = None;
    }

    fn clone_box(&self) -> Box<dyn StateChannel> {
        Box::new(self.clone())
    }
}

/// Deduplication strategy for `AppendListChannel`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListDedupPolicy {
    #[default]
    None,
    /// Suppress items whose canonical JSON value already exists in the list.
    ExactValue,
    /// Suppress object items sharing an already-present string/number field (e.g. `"id"`).
    ByObjectField(String),
}

/// How incoming JSON writes are appended into `AppendListChannel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ListWriteMode {
    /// If a write payload is `Value::Array`, concatenate its elements; otherwise push the single value.
    #[default]
    ConcatArraysOrPush,
    /// Always push the incoming JSON value as a single element, even if it is an array.
    PushElement,
}

/// Multi-writer ordered log/list accumulator channel (`operator.add` reducer).
#[derive(Debug, Clone)]
pub struct AppendListChannel {
    key: ChannelKey,
    items: VecDeque<Value>,
    max_items: Option<usize>,
    dedup_policy: ListDedupPolicy,
    write_mode: ListWriteMode,
    updated_at: Option<SuperstepIndex>,
}

impl AppendListChannel {
    pub fn new(key: ChannelKey) -> Self {
        Self {
            key,
            items: VecDeque::new(),
            max_items: None,
            dedup_policy: ListDedupPolicy::None,
            write_mode: ListWriteMode::ConcatArraysOrPush,
            updated_at: None,
        }
    }

    pub fn with_max_items(mut self, max_items: usize) -> Self {
        self.max_items = Some(max_items.max(1));
        self
    }

    pub fn with_dedup(mut self, dedup: ListDedupPolicy) -> Self {
        self.dedup_policy = dedup;
        self
    }

    pub fn with_write_mode(mut self, mode: ListWriteMode) -> Self {
        self.write_mode = mode;
        self
    }

    fn should_insert(&self, candidate: &Value) -> bool {
        match &self.dedup_policy {
            ListDedupPolicy::None => true,
            ListDedupPolicy::ExactValue => {
                let norm = canonicalize_json(candidate);
                !self.items.iter().any(|existing| canonicalize_json(existing) == norm)
            }
            ListDedupPolicy::ByObjectField(field) => {
                let Some(cand_key) = candidate.as_object().and_then(|o| o.get(field)) else {
                    return true;
                };
                !self.items.iter().any(|existing| {
                    existing
                        .as_object()
                        .and_then(|o| o.get(field))
                        .is_some_and(|v| v == cand_key)
                })
            }
        }
    }

    fn push_one(&mut self, item: Value) -> bool {
        if !self.should_insert(&item) {
            return false;
        }
        self.items.push_back(item);
        if let Some(cap) = self.max_items {
            while self.items.len() > cap {
                self.items.pop_front();
            }
        }
        true
    }
}

impl StateChannel for AppendListChannel {
    fn key(&self) -> &ChannelKey {
        &self.key
    }

    fn kind(&self) -> ChannelKind {
        ChannelKind::AppendList
    }

    fn is_available(&self) -> bool {
        true
    }

    fn read_value(&self) -> Option<Value> {
        Some(Value::Array(self.items.iter().cloned().collect()))
    }

    fn apply_writes(
        &mut self,
        superstep: SuperstepIndex,
        writes: &[ChannelWrite],
    ) -> WorkflowResult<bool> {
        if writes.is_empty() {
            return Ok(false);
        }
        let mut sorted: Vec<&ChannelWrite> = writes.iter().collect();
        sorted.sort_by(|a, b| a.writer.cmp(&b.writer));

        let mut mutated = false;
        for write in sorted {
            match (&self.write_mode, &write.value) {
                (ListWriteMode::ConcatArraysOrPush, Value::Array(arr)) => {
                    for elem in arr {
                        if self.push_one(elem.clone()) {
                            mutated = true;
                        }
                    }
                }
                _ => {
                    if self.push_one(write.value.clone()) {
                        mutated = true;
                    }
                }
            }
        }
        if mutated {
            self.updated_at = Some(superstep);
        }
        Ok(mutated)
    }

    fn seed_value(&mut self, value: Value) -> WorkflowResult<()> {
        match value {
            Value::Array(arr) => {
                self.items.clear();
                for elem in arr {
                    let _ = self.push_one(elem);
                }
                Ok(())
            }
            Value::Null => {
                self.items.clear();
                Ok(())
            }
            other => Err(ChannelError::SchemaTypeMismatch {
                channel: self.key.as_str().to_owned(),
                expected: "array".to_owned(),
                actual: json_type_name(&other).to_owned(),
            }
            .into()),
        }
    }

    fn export_checkpoint(&self) -> ChannelCheckpointEnvelope {
        ChannelCheckpointEnvelope {
            key: self.key.clone(),
            kind: ChannelKind::AppendList,
            value: self.read_value(),
            updated_at_superstep: self.updated_at,
            last_writer: None,
            internal_meta: Value::Null,
        }
    }

    fn import_checkpoint(&mut self, envelope: &ChannelCheckpointEnvelope) -> WorkflowResult<()> {
        self.updated_at = envelope.updated_at_superstep;
        if let Some(val) = &envelope.value {
            self.seed_value(val.clone())?;
        } else {
            self.items.clear();
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.items.clear();
        self.updated_at = None;
    }

    fn clone_box(&self) -> Box<dyn StateChannel> {
        Box::new(self.clone())
    }
}

/// Strategy for combining object fields in `MergeMapChannel`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MapMergePolicy {
    /// Later writers overwrite top-level keys deterministically in `NodeId` order.
    #[default]
    ShallowOverwrite,
    /// Nested JSON objects are recursively merged; arrays/scalars overwrite.
    DeepRecursive,
    /// Numeric values sharing a key are summed (`i64` / `f64`), other scalars overwrite.
    NumericAccumulate,
    /// Concurrent writers touching the exact same top-level key in one superstep raise an error.
    RejectSameStepKeyCollision,
}

/// Multi-writer JSON dictionary/map reducer channel.
#[derive(Debug, Clone)]
pub struct MergeMapChannel {
    key: ChannelKey,
    entries: Map<String, Value>,
    policy: MapMergePolicy,
    null_tombstone_deletes: bool,
    updated_at: Option<SuperstepIndex>,
}

impl MergeMapChannel {
    pub fn new(key: ChannelKey) -> Self {
        Self {
            key,
            entries: Map::new(),
            policy: MapMergePolicy::ShallowOverwrite,
            null_tombstone_deletes: false,
            updated_at: None,
        }
    }

    pub fn with_policy(mut self, policy: MapMergePolicy) -> Self {
        self.policy = policy;
        self
    }

    pub fn with_null_tombstones(mut self, enabled: bool) -> Self {
        self.null_tombstone_deletes = enabled;
        self
    }

    fn merge_value(
        policy: MapMergePolicy,
        null_deletes: bool,
        target: &mut Map<String, Value>,
        incoming: &Map<String, Value>,
    ) {
        for (k, v) in incoming {
            if null_deletes && v.is_null() {
                target.remove(k);
                continue;
            }
            match (policy, target.get_mut(k), v) {
                (MapMergePolicy::DeepRecursive, Some(Value::Object(existing_obj)), Value::Object(inc_obj)) => {
                    Self::merge_value(policy, null_deletes, existing_obj, inc_obj);
                }
                (MapMergePolicy::NumericAccumulate, Some(existing_val), inc_val)
                    if existing_val.is_number() && inc_val.is_number() =>
                {
                    if let (Some(a), Some(b)) = (existing_val.as_i64(), inc_val.as_i64()) {
                        *existing_val = Value::from(a.saturating_add(b));
                    } else if let (Some(a), Some(b)) = (existing_val.as_f64(), inc_val.as_f64()) {
                        *existing_val = serde_json::Number::from_f64(a + b)
                            .map_or(inc_val.clone(), Value::Number);
                    } else {
                        *existing_val = inc_val.clone();
                    }
                }
                _ => {
                    target.insert(k.clone(), v.clone());
                }
            }
        }
    }
}

impl StateChannel for MergeMapChannel {
    fn key(&self) -> &ChannelKey {
        &self.key
    }

    fn kind(&self) -> ChannelKind {
        ChannelKind::MergeMap
    }

    fn is_available(&self) -> bool {
        true
    }

    fn read_value(&self) -> Option<Value> {
        Some(Value::Object(self.entries.clone()))
    }

    fn apply_writes(
        &mut self,
        superstep: SuperstepIndex,
        writes: &[ChannelWrite],
    ) -> WorkflowResult<bool> {
        if writes.is_empty() {
            return Ok(false);
        }
        let mut sorted: Vec<&ChannelWrite> = writes.iter().collect();
        sorted.sort_by(|a, b| a.writer.cmp(&b.writer));

        let before = self.entries.clone();
        let mut touched_keys_in_step = BTreeSet::new();

        for write in sorted {
            let Some(obj) = write.value.as_object() else {
                return Err(ChannelError::SchemaTypeMismatch {
                    channel: self.key.as_str().to_owned(),
                    expected: "object".to_owned(),
                    actual: json_type_name(&write.value).to_owned(),
                }
                .into());
            };

            if self.policy == MapMergePolicy::RejectSameStepKeyCollision {
                for k in obj.keys() {
                    if !touched_keys_in_step.insert(k.clone()) {
                        return Err(ChannelError::MapKeyCollision {
                            channel: self.key.as_str().to_owned(),
                            key: k.clone(),
                        }
                        .into());
                    }
                }
            }
            Self::merge_value(
                self.policy,
                self.null_tombstone_deletes,
                &mut self.entries,
                obj,
            );
        }

        let changed = self.entries != before;
        if changed {
            self.updated_at = Some(superstep);
        }
        Ok(changed)
    }

    fn seed_value(&mut self, value: Value) -> WorkflowResult<()> {
        match value {
            Value::Object(map) => {
                self.entries = map;
                Ok(())
            }
            Value::Null => {
                self.entries.clear();
                Ok(())
            }
            other => Err(ChannelError::SchemaTypeMismatch {
                channel: self.key.as_str().to_owned(),
                expected: "object".to_owned(),
                actual: json_type_name(&other).to_owned(),
            }
            .into()),
        }
    }

    fn export_checkpoint(&self) -> ChannelCheckpointEnvelope {
        ChannelCheckpointEnvelope {
            key: self.key.clone(),
            kind: ChannelKind::MergeMap,
            value: self.read_value(),
            updated_at_superstep: self.updated_at,
            last_writer: None,
            internal_meta: Value::Null,
        }
    }

    fn import_checkpoint(&mut self, envelope: &ChannelCheckpointEnvelope) -> WorkflowResult<()> {
        self.updated_at = envelope.updated_at_superstep;
        if let Some(val) = &envelope.value {
            self.seed_value(val.clone())?;
        } else {
            self.entries.clear();
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.entries.clear();
        self.updated_at = None;
    }

    fn clone_box(&self) -> Box<dyn StateChannel> {
        Box::new(self.clone())
    }
}

pub use crate::workflow_graph::sync_channels::{
    BinaryReduceFn, BinaryReducerChannel, EphemeralBarrierChannel, TopicChannel, TopicMessage,
};

pub(crate) fn json_type_name(v: &Value) -> &'static str {
    match v {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn last_value_rejects_concurrent_writes_by_default() {
        let key = ChannelKey::new("answer").unwrap();
        let mut ch = LastValueChannel::new(key.clone());
        let w1 = ChannelWrite::new(
            key.clone(),
            NodeId::user("node_a").unwrap(),
            json!(1),
            SuperstepIndex(1),
        );
        let w2 = ChannelWrite::new(
            key,
            NodeId::user("node_b").unwrap(),
            json!(2),
            SuperstepIndex(1),
        );
        let err = ch.apply_writes(SuperstepIndex(1), &[w1, w2]).unwrap_err();
        assert_eq!(
            err.class(),
            crate::workflow_graph::error::ErrorClass::InvalidStateUpdate
        );
    }

    #[test]
    fn append_list_merges_and_deduplicates_deterministically() {
        let key = ChannelKey::new("messages").unwrap();
        let mut ch = AppendListChannel::new(key.clone())
            .with_dedup(ListDedupPolicy::ByObjectField("id".to_owned()))
            .with_max_items(3);
        let w_b = ChannelWrite::new(
            key.clone(),
            NodeId::user("worker_b").unwrap(),
            json!([{"id": "2", "t": "b"}, {"id": "3", "t": "c"}]),
            SuperstepIndex(0),
        );
        let w_a = ChannelWrite::new(
            key,
            NodeId::user("worker_a").unwrap(),
            json!([{"id": "1", "t": "a"}, {"id": "2", "t": "dup"}]),
            SuperstepIndex(0),
        );
        ch.apply_writes(SuperstepIndex(0), &[w_b, w_a]).unwrap();
        let out = ch.read_value().unwrap();
        assert_eq!(
            out,
            json!([{"id": "1", "t": "a"}, {"id": "2", "t": "dup"}, {"id": "3", "t": "c"}])
        );
    }
}
