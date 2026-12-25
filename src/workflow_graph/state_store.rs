use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workflow_graph::channels::{
    ChannelCheckpointEnvelope, ChannelKind, LastValueChannel, StateChannel, json_type_name,
};
use crate::workflow_graph::error::{ChannelError, WorkflowResult};
use crate::workflow_graph::types::{
    ChannelKey, ChannelWrite, NodeId, StateFingerprint, StateVersion, SuperstepIndex, TypedState,
};

/// Optional JSON value constraint enforced prior to committing channel writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ValueTypeConstraint {
    #[default]
    Any,
    Object,
    NullOrObject,
    Array,
    String,
    Number,
    Integer,
    Boolean,
}

impl ValueTypeConstraint {
    pub fn matches(self, value: &Value) -> bool {
        match self {
            Self::Any => true,
            Self::Object => value.is_object(),
            Self::NullOrObject => value.is_null() || value.is_object(),
            Self::Array => value.is_array(),
            Self::String => value.is_string(),
            Self::Number => value.is_number(),
            Self::Integer => value.is_i64() || value.is_u64(),
            Self::Boolean => value.is_boolean(),
        }
    }

    pub fn expected_label(self) -> &'static str {
        match self {
            Self::Any => "any",
            Self::Object => "object",
            Self::NullOrObject => "null|object",
            Self::Array => "array",
            Self::String => "string",
            Self::Number => "number",
            Self::Integer => "integer",
            Self::Boolean => "boolean",
        }
    }
}

/// Recorded mutation of a single channel across one superstep commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelDelta {
    pub channel: ChannelKey,
    pub kind: ChannelKind,
    pub previous_value: Option<Value>,
    pub new_value: Option<Value>,
    pub writers: Vec<NodeId>,
}

/// Summary of all channel mutations applied during a committed superstep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateDiff {
    pub superstep: SuperstepIndex,
    pub previous_version: StateVersion,
    pub new_version: StateVersion,
    pub previous_fingerprint: StateFingerprint,
    pub new_fingerprint: StateFingerprint,
    pub deltas: Vec<ChannelDelta>,
}

impl StateDiff {
    pub fn is_empty(&self) -> bool {
        self.deltas.is_empty()
    }

    pub fn touched_channels(&self) -> BTreeSet<ChannelKey> {
        self.deltas.iter().map(|d| d.channel.clone()).collect()
    }
}

/// Complete serializable snapshot of a `ChannelRegistry` at a superstep boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RegistryCheckpoint {
    pub version: StateVersion,
    pub superstep: SuperstepIndex,
    pub fingerprint: StateFingerprint,
    pub envelopes: BTreeMap<ChannelKey, ChannelCheckpointEnvelope>,
}

/// Immutable, race-free read-only snapshot of workflow state handed to concurrent
/// nodes and conditional edge routers during a superstep.
#[derive(Debug, Clone)]
pub struct GraphStateView {
    version: StateVersion,
    superstep: SuperstepIndex,
    fingerprint: StateFingerprint,
    values: Arc<BTreeMap<ChannelKey, Value>>,
    ready_barriers: Arc<BTreeSet<ChannelKey>>,
}

impl GraphStateView {
    pub fn new(
        version: StateVersion,
        superstep: SuperstepIndex,
        values: BTreeMap<ChannelKey, Value>,
        ready_barriers: BTreeSet<ChannelKey>,
    ) -> Self {
        let fingerprint = StateFingerprint::compute(&values);
        Self {
            version,
            superstep,
            fingerprint,
            values: Arc::new(values),
            ready_barriers: Arc::new(ready_barriers),
        }
    }

    pub fn version(&self) -> StateVersion {
        self.version
    }

    pub fn superstep(&self) -> SuperstepIndex {
        self.superstep
    }

    pub fn fingerprint(&self) -> &StateFingerprint {
        &self.fingerprint
    }

    pub fn raw_channels(&self) -> &BTreeMap<ChannelKey, Value> {
        &self.values
    }

    pub fn get_raw(&self, channel_name: &str) -> Option<&Value> {
        let key = ChannelKey::new(channel_name).ok()?;
        self.values.get(&key)
    }

    pub fn get_typed<T: serde::de::DeserializeOwned>(&self, channel_name: &str) -> WorkflowResult<T> {
        let key = ChannelKey::new(channel_name)?;
        let val = self
            .values
            .get(&key)
            .ok_or_else(|| ChannelError::UninitializedChannel {
                channel: channel_name.to_owned(),
            })?;
        let parsed = serde_json::from_value::<T>(val.clone())?;
        Ok(parsed)
    }

    pub fn is_barrier_ready(&self, channel: &ChannelKey) -> bool {
        self.ready_barriers.contains(channel)
    }

    pub fn ready_barriers(&self) -> &BTreeSet<ChannelKey> {
        &self.ready_barriers
    }

    /// Projects the consolidated channel snapshot into a typed user state struct `S`.
    pub fn project<S: TypedState>(&self) -> WorkflowResult<S> {
        S::from_channel_map(&self.values)
    }
}

/// Transactional state store managing all typed channels for a workflow execution.
#[derive(Debug, Clone)]
pub struct ChannelRegistry {
    channels: BTreeMap<ChannelKey, Box<dyn StateChannel>>,
    constraints: BTreeMap<ChannelKey, ValueTypeConstraint>,
    allow_implicit_last_value: bool,
    version: StateVersion,
    last_superstep: SuperstepIndex,
}

impl Default for ChannelRegistry {
    fn default() -> Self {
        Self::new(true)
    }
}

impl ChannelRegistry {
    pub fn new(allow_implicit_last_value: bool) -> Self {
        Self {
            channels: BTreeMap::new(),
            constraints: BTreeMap::new(),
            allow_implicit_last_value,
            version: StateVersion(0),
            last_superstep: SuperstepIndex::ZERO,
        }
    }

    pub fn version(&self) -> StateVersion {
        self.version
    }

    pub fn allow_implicit_channels(&self) -> bool {
        self.allow_implicit_last_value
    }

    pub fn set_allow_implicit_channels(&mut self, allow: bool) {
        self.allow_implicit_last_value = allow;
    }

    pub fn register_channel(&mut self, channel: Box<dyn StateChannel>) {
        let key = channel.key().clone();
        self.channels.insert(key, channel);
    }

    pub fn register_channel_with_constraint(
        &mut self,
        channel: Box<dyn StateChannel>,
        constraint: ValueTypeConstraint,
    ) {
        let key = channel.key().clone();
        self.channels.insert(key.clone(), channel);
        self.constraints.insert(key, constraint);
    }

    pub fn contains_channel(&self, key: &ChannelKey) -> bool {
        self.channels.contains_key(key)
    }

    pub fn get_channel(&self, key: &ChannelKey) -> Option<&dyn StateChannel> {
        self.channels.get(key).map(Box::as_ref)
    }

    pub fn channels(&self) -> &BTreeMap<ChannelKey, Box<dyn StateChannel>> {
        &self.channels
    }

    /// Initializes the registry from an initial typed user state `S`.
    /// Existing registered channels keep their custom reducer kinds (`AppendList`, `MergeMap`, etc.)
    /// while unconfigured fields create implicit `LastValueChannel` slots when permitted.
    pub fn seed_from_typed_state<S: TypedState>(&mut self, initial: &S) -> WorkflowResult<()> {
        let map = initial.to_channel_map()?;
        for (key, value) in map {
            if let Some(constraint) = self.constraints.get(&key)
                && !constraint.matches(&value)
            {
                return Err(ChannelError::SchemaTypeMismatch {
                    channel: key.as_str().to_owned(),
                    expected: constraint.expected_label().to_owned(),
                    actual: json_type_name(&value).to_owned(),
                }
                .into());
            }

            if let Some(existing) = self.channels.get_mut(&key) {
                existing.seed_value(value)?;
            } else if self.allow_implicit_last_value {
                let ch = LastValueChannel::new(key.clone()).with_default(value);
                self.channels.insert(key, Box::new(ch));
            } else {
                return Err(ChannelError::UnknownChannel {
                    channel: key.as_str().to_owned(),
                }
                .into());
            }
        }
        Ok(())
    }

    /// Collects all currently available channel values into an ordered `BTreeMap`.
    pub fn materialize_values(&self) -> BTreeMap<ChannelKey, Value> {
        let mut out = BTreeMap::new();
        for (key, ch) in &self.channels {
            if ch.is_available()
                && let Some(val) = ch.read_value()
            {
                out.insert(key.clone(), val);
            }
        }
        out
    }

    /// Produces an immutable `GraphStateView` for concurrent superstep readers.
    pub fn snapshot_view(&self, superstep: SuperstepIndex) -> GraphStateView {
        let values = self.materialize_values();
        let mut ready_barriers = BTreeSet::new();
        for (key, ch) in &self.channels {
            if ch.kind() == ChannelKind::EphemeralBarrier && ch.is_available() {
                ready_barriers.insert(key.clone());
            }
        }
        GraphStateView::new(self.version, superstep, values, ready_barriers)
    }

    /// Computes the cryptographic SHA-256 fingerprint of current observable state.
    pub fn fingerprint(&self) -> StateFingerprint {
        StateFingerprint::compute(&self.materialize_values())
    }

    /// Atomically validates, stages, reduces, and commits all writes produced during `superstep`.
    /// If any channel reports a concurrent conflict, schema mismatch, or reducer failure,
    /// none of the mutations are committed to `self`.
    pub fn commit_superstep_writes(
        &mut self,
        superstep: SuperstepIndex,
        writes: &[ChannelWrite],
    ) -> WorkflowResult<StateDiff> {
        let prev_version = self.version;
        let prev_values = self.materialize_values();
        let prev_fingerprint = StateFingerprint::compute(&prev_values);

        // Group writes deterministically by target channel key.
        let mut grouped: BTreeMap<ChannelKey, Vec<ChannelWrite>> = BTreeMap::new();
        for write in writes {
            grouped
                .entry(write.channel.clone())
                .or_default()
                .push(write.clone());
        }

        // Copy-on-write clone of all channels so partial failures leave `self` untouched.
        let mut staged_channels = self.channels.clone();

        for (channel_key, channel_writes) in &grouped {
            if let Some(constraint) = self.constraints.get(channel_key) {
                for w in channel_writes {
                    if !constraint.matches(&w.value) {
                        return Err(ChannelError::SchemaTypeMismatch {
                            channel: channel_key.as_str().to_owned(),
                            expected: constraint.expected_label().to_owned(),
                            actual: json_type_name(&w.value).to_owned(),
                        }
                        .into());
                    }
                }
            }

            if !staged_channels.contains_key(channel_key) {
                if self.allow_implicit_last_value {
                    staged_channels.insert(
                        channel_key.clone(),
                        Box::new(LastValueChannel::new(channel_key.clone())),
                    );
                } else {
                    return Err(ChannelError::UnknownChannel {
                        channel: channel_key.as_str().to_owned(),
                    }
                    .into());
                }
            }
        }

        // First advance end-of-superstep lifecycle hooks on channels that were readable during `superstep`
        // (e.g., expiring previously-consumed EphemeralBarrier or TopicChannel messages),
        // THEN apply fresh writes emitted during `superstep` so newly published messages live for `superstep + 1`.
        let mut touched_by_expiry = BTreeSet::new();
        for (key, ch) in &mut staged_channels {
            if ch.on_superstep_end(superstep) {
                touched_by_expiry.insert(key.clone());
            }
        }

        let mut deltas = Vec::new();
        for (channel_key, mut channel_writes) in grouped {
            channel_writes.sort_by(|a, b| a.writer.cmp(&b.writer));
            let ch = staged_channels
                .get_mut(&channel_key)
                .expect("channel guaranteed present in staged map");
            let mutated = ch.apply_writes(superstep, &channel_writes)?;
            let new_val = if ch.is_available() {
                ch.read_value()
            } else {
                None
            };
            let prev_val = prev_values.get(&channel_key).cloned();
            if mutated || prev_val != new_val {
                let mut writers: Vec<NodeId> =
                    channel_writes.iter().map(|w| w.writer.clone()).collect();
                writers.dedup();
                deltas.push(ChannelDelta {
                    channel: channel_key.clone(),
                    kind: ch.kind(),
                    previous_value: prev_val,
                    new_value: new_val,
                    writers,
                });
            }
            touched_by_expiry.remove(&channel_key);
        }

        for expired_key in touched_by_expiry {
            if let Some(ch) = staged_channels.get(&expired_key) {
                let prev_val = prev_values.get(&expired_key).cloned();
                let new_val = if ch.is_available() {
                    ch.read_value()
                } else {
                    None
                };
                if prev_val != new_val {
                    deltas.push(ChannelDelta {
                        channel: expired_key,
                        kind: ch.kind(),
                        previous_value: prev_val,
                        new_value: new_val,
                        writers: Vec::new(),
                    });
                }
            }
        }

        // Swap staged channels atomically into live registry.
        self.channels = staged_channels;
        self.last_superstep = superstep;
        if !deltas.is_empty() {
            self.version = self.version.next();
        }
        let next_values = self.materialize_values();
        let new_fingerprint = StateFingerprint::compute(&next_values);

        Ok(StateDiff {
            superstep,
            previous_version: prev_version,
            new_version: self.version,
            previous_fingerprint: prev_fingerprint,
            new_fingerprint,
            deltas,
        })
    }

    /// Exports a full serializable checkpoint of all channels for durable SQLite storage or time-travel forks.
    pub fn export_checkpoint(&self) -> RegistryCheckpoint {
        let mut envelopes = BTreeMap::new();
        for (key, ch) in &self.channels {
            envelopes.insert(key.clone(), ch.export_checkpoint());
        }
        RegistryCheckpoint {
            version: self.version,
            superstep: self.last_superstep,
            fingerprint: self.fingerprint(),
            envelopes,
        }
    }

    /// Restores registry state from a `RegistryCheckpoint`.
    pub fn import_checkpoint(&mut self, checkpoint: &RegistryCheckpoint) -> WorkflowResult<()> {
        for (key, envelope) in &checkpoint.envelopes {
            if let Some(ch) = self.channels.get_mut(key) {
                ch.import_checkpoint(envelope)?;
            } else if self.allow_implicit_last_value {
                let mut ch = LastValueChannel::new(key.clone());
                ch.import_checkpoint(envelope)?;
                self.channels.insert(key.clone(), Box::new(ch));
            } else {
                return Err(ChannelError::UnknownChannel {
                    channel: key.as_str().to_owned(),
                }
                .into());
            }
        }
        self.version = checkpoint.version;
        self.last_superstep = checkpoint.superstep;
        Ok(())
    }

    pub fn reset_all(&mut self) {
        for ch in self.channels.values_mut() {
            ch.reset();
        }
        self.version = StateVersion(0);
        self.last_superstep = SuperstepIndex::ZERO;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::channels::AppendListChannel;
    use serde_json::json;

    #[test]
    fn commit_superstep_writes_rolls_back_atomically_on_conflict() {
        let mut reg = ChannelRegistry::new(true);
        let log_key = ChannelKey::new("log").unwrap();
        let val_key = ChannelKey::new("single_slot").unwrap();
        reg.register_channel(Box::new(AppendListChannel::new(log_key.clone())));
        reg.register_channel(Box::new(LastValueChannel::new(val_key.clone())));

        let a = NodeId::user("node_a").unwrap();
        let b = NodeId::user("node_b").unwrap();

        reg.commit_superstep_writes(
            SuperstepIndex(0),
            &[ChannelWrite::new(
                log_key.clone(),
                a.clone(),
                json!(["init"]),
                SuperstepIndex(0),
            )],
        )
        .unwrap();
        let v_before = reg.version();
        let fp_before = reg.fingerprint();

        // Superstep 1 attempts a valid AppendList write AND an invalid conflicting LastValue write.
        let conflicting = vec![
            ChannelWrite::new(log_key.clone(), a.clone(), json!(["step1"]), SuperstepIndex(1)),
            ChannelWrite::new(val_key.clone(), a, json!(10), SuperstepIndex(1)),
            ChannelWrite::new(val_key, b, json!(20), SuperstepIndex(1)),
        ];
        assert!(
            reg.commit_superstep_writes(SuperstepIndex(1), &conflicting)
                .is_err()
        );

        // Verify AppendList was NOT mutated when the superstep transaction aborted.
        assert_eq!(reg.version(), v_before);
        assert_eq!(reg.fingerprint(), fp_before);
        assert_eq!(
            reg.snapshot_view(SuperstepIndex(1)).get_raw("log"),
            Some(&json!(["init"]))
        );

        // Checkpoint export/import roundtrip preserves exact state fingerprint.
        let ckpt = reg.export_checkpoint();
        let mut restored = ChannelRegistry::new(true);
        restored.register_channel(Box::new(AppendListChannel::new(log_key)));
        restored.import_checkpoint(&ckpt).unwrap();
        assert_eq!(restored.fingerprint(), fp_before);
    }
}
