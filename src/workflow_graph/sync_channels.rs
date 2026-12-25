use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use crate::workflow_graph::channels::{ChannelCheckpointEnvelope, ChannelKind, StateChannel};
use crate::workflow_graph::error::{ChannelError, WorkflowResult};
use crate::workflow_graph::types::{ChannelKey, ChannelWrite, NodeId, SuperstepIndex};

/// Envelope stored inside a `TopicChannel` pub/sub stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TopicMessage {
    pub sequence: u64,
    pub sender: NodeId,
    pub published_superstep: SuperstepIndex,
    pub payload: Value,
}

/// Pub/sub multi-message topic channel with configurable sliding superstep retention window.
/// With `retention_supersteps == 1` (default), messages published in superstep `k` are visible
/// in superstep `k + 1` and automatically purged at the end of superstep `k + 1` unless new
/// messages arrive (matching LangGraph `Topic(..., accumulate=False)` semantics).
#[derive(Debug, Clone)]
pub struct TopicChannel {
    key: ChannelKey,
    messages: VecDeque<TopicMessage>,
    retention_supersteps: u64,
    accumulate_forever: bool,
    unwrap_payloads_on_read: bool,
    next_sequence: u64,
    updated_at: Option<SuperstepIndex>,
}

impl TopicChannel {
    pub fn new(key: ChannelKey) -> Self {
        Self {
            key,
            messages: VecDeque::new(),
            retention_supersteps: 1,
            accumulate_forever: false,
            unwrap_payloads_on_read: true,
            next_sequence: 1,
            updated_at: None,
        }
    }

    /// Retains messages for `steps` supersteps after publication before expiring them.
    pub fn with_retention_supersteps(mut self, steps: u64) -> Self {
        self.retention_supersteps = steps.max(1);
        self.accumulate_forever = false;
        self
    }

    /// Disables expiration so all published topic messages persist across the run.
    pub fn with_accumulate(mut self, accumulate: bool) -> Self {
        self.accumulate_forever = accumulate;
        self
    }

    /// Controls whether `read_value()` emits raw payloads `[payload, ...]` or full `TopicMessage` envelopes.
    pub fn with_envelope_projection(mut self, full_envelopes: bool) -> Self {
        self.unwrap_payloads_on_read = !full_envelopes;
        self
    }

    pub fn messages(&self) -> &VecDeque<TopicMessage> {
        &self.messages
    }
}

impl StateChannel for TopicChannel {
    fn key(&self) -> &ChannelKey {
        &self.key
    }

    fn kind(&self) -> ChannelKind {
        ChannelKind::TopicChannel
    }

    fn is_available(&self) -> bool {
        !self.messages.is_empty()
    }

    fn read_value(&self) -> Option<Value> {
        if self.messages.is_empty() {
            return Some(Value::Array(Vec::new()));
        }
        let items: Vec<Value> = if self.unwrap_payloads_on_read {
            self.messages.iter().map(|m| m.payload.clone()).collect()
        } else {
            self.messages
                .iter()
                .filter_map(|m| serde_json::to_value(m).ok())
                .collect()
        };
        Some(Value::Array(items))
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

        for write in sorted {
            let seq = self.next_sequence;
            self.next_sequence = self.next_sequence.saturating_add(1);
            self.messages.push_back(TopicMessage {
                sequence: seq,
                sender: write.writer.clone(),
                published_superstep: superstep,
                payload: write.value.clone(),
            });
        }
        self.updated_at = Some(superstep);
        Ok(true)
    }

    fn on_superstep_end(&mut self, superstep: SuperstepIndex) -> bool {
        if self.accumulate_forever || self.messages.is_empty() {
            return false;
        }
        let before_len = self.messages.len();
        let ttl = self.retention_supersteps;
        self.messages.retain(|msg| {
            let age = superstep
                .as_u64()
                .saturating_sub(msg.published_superstep.as_u64());
            age < ttl
        });
        self.messages.len() != before_len
    }

    fn seed_value(&mut self, value: Value) -> WorkflowResult<()> {
        self.messages.clear();
        if let Value::Array(arr) = value {
            for item in arr {
                let seq = self.next_sequence;
                self.next_sequence = self.next_sequence.saturating_add(1);
                self.messages.push_back(TopicMessage {
                    sequence: seq,
                    sender: NodeId::start(),
                    published_superstep: SuperstepIndex::ZERO,
                    payload: item,
                });
            }
        } else if !value.is_null() {
            let seq = self.next_sequence;
            self.next_sequence = self.next_sequence.saturating_add(1);
            self.messages.push_back(TopicMessage {
                sequence: seq,
                sender: NodeId::start(),
                published_superstep: SuperstepIndex::ZERO,
                payload: value,
            });
        }
        Ok(())
    }

    fn export_checkpoint(&self) -> ChannelCheckpointEnvelope {
        let meta = serde_json::json!({
            "next_sequence": self.next_sequence,
            "messages": self.messages,
        });
        ChannelCheckpointEnvelope {
            key: self.key.clone(),
            kind: ChannelKind::TopicChannel,
            value: self.is_available().then(|| self.read_value()).flatten(),
            updated_at_superstep: self.updated_at,
            last_writer: None,
            internal_meta: meta,
        }
    }

    fn import_checkpoint(&mut self, envelope: &ChannelCheckpointEnvelope) -> WorkflowResult<()> {
        self.updated_at = envelope.updated_at_superstep;
        if let Some(obj) = envelope.internal_meta.as_object() {
            if let Some(seq) = obj.get("next_sequence").and_then(Value::as_u64) {
                self.next_sequence = seq;
            }
            if let Some(msgs_val) = obj.get("messages") {
                let msgs: VecDeque<TopicMessage> = serde_json::from_value(msgs_val.clone())?;
                self.messages = msgs;
                return Ok(());
            }
        }
        if let Some(v) = &envelope.value {
            self.seed_value(v.clone())?;
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.messages.clear();
        self.next_sequence = 1;
        self.updated_at = None;
    }

    fn clone_box(&self) -> Box<dyn StateChannel> {
        Box::new(self.clone())
    }
}

/// Rendezvous join channel (`NamedBarrierValue`) waiting for contributions from every producer
/// in `expected_sources`. Once every expected producer has written, the channel transitions to
/// `ready` for exactly one downstream consuming superstep and then automatically clears.
#[derive(Debug, Clone)]
pub struct EphemeralBarrierChannel {
    key: ChannelKey,
    expected_sources: BTreeSet<NodeId>,
    staged_contributions: BTreeMap<NodeId, Value>,
    completed_step: Option<SuperstepIndex>,
}

impl EphemeralBarrierChannel {
    pub fn new(key: ChannelKey, expected_sources: BTreeSet<NodeId>) -> Self {
        Self {
            key,
            expected_sources,
            staged_contributions: BTreeMap::new(),
            completed_step: None,
        }
    }

    pub fn is_satisfied(&self) -> bool {
        !self.expected_sources.is_empty()
            && self
                .expected_sources
                .iter()
                .all(|src| self.staged_contributions.contains_key(src))
    }

    pub fn pending_sources(&self) -> Vec<NodeId> {
        self.expected_sources
            .iter()
            .filter(|src| !self.staged_contributions.contains_key(*src))
            .cloned()
            .collect()
    }
}

impl StateChannel for EphemeralBarrierChannel {
    fn key(&self) -> &ChannelKey {
        &self.key
    }

    fn kind(&self) -> ChannelKind {
        ChannelKind::EphemeralBarrier
    }

    fn is_available(&self) -> bool {
        self.is_satisfied()
    }

    fn read_value(&self) -> Option<Value> {
        if !self.is_satisfied() {
            return None;
        }
        let mut out = Map::with_capacity(self.staged_contributions.len());
        for (node, val) in &self.staged_contributions {
            out.insert(node.as_str().to_owned(), val.clone());
        }
        Some(Value::Object(out))
    }

    fn apply_writes(
        &mut self,
        superstep: SuperstepIndex,
        writes: &[ChannelWrite],
    ) -> WorkflowResult<bool> {
        if writes.is_empty() {
            return Ok(false);
        }
        let mut seen_in_step = BTreeSet::new();
        for write in writes {
            if !self.expected_sources.contains(&write.writer) {
                return Err(ChannelError::UnexpectedBarrierProducer {
                    channel: self.key.as_str().to_owned(),
                    writer: write.writer.as_str().to_owned(),
                    expected: self
                        .expected_sources
                        .iter()
                        .map(|n| n.as_str().to_owned())
                        .collect(),
                }
                .into());
            }
            if !seen_in_step.insert(write.writer.clone()) {
                return Err(ChannelError::DuplicateBarrierContribution {
                    channel: self.key.as_str().to_owned(),
                    writer: write.writer.as_str().to_owned(),
                    superstep: superstep.as_u64(),
                }
                .into());
            }
            self.staged_contributions
                .insert(write.writer.clone(), write.value.clone());
        }

        if self.is_satisfied() && self.completed_step.is_none() {
            self.completed_step = Some(superstep);
        }
        Ok(true)
    }

    fn on_superstep_end(&mut self, superstep: SuperstepIndex) -> bool {
        if let Some(done_step) = self.completed_step
            && superstep.as_u64() > done_step.as_u64()
        {
            self.staged_contributions.clear();
            self.completed_step = None;
            return true;
        }
        false
    }

    fn seed_value(&mut self, value: Value) -> WorkflowResult<()> {
        if let Value::Object(map) = value {
            self.staged_contributions.clear();
            for (k, v) in map {
                let node = NodeId::endpoint(k)?;
                if self.expected_sources.contains(&node) {
                    self.staged_contributions.insert(node, v);
                }
            }
            if self.is_satisfied() {
                self.completed_step = Some(SuperstepIndex::ZERO);
            }
        }
        Ok(())
    }

    fn export_checkpoint(&self) -> ChannelCheckpointEnvelope {
        let meta = serde_json::json!({
            "staged": self.staged_contributions,
            "completed_step": self.completed_step,
        });
        ChannelCheckpointEnvelope {
            key: self.key.clone(),
            kind: ChannelKind::EphemeralBarrier,
            value: self.read_value(),
            updated_at_superstep: self.completed_step,
            last_writer: None,
            internal_meta: meta,
        }
    }

    fn import_checkpoint(&mut self, envelope: &ChannelCheckpointEnvelope) -> WorkflowResult<()> {
        if let Some(obj) = envelope.internal_meta.as_object() {
            if let Some(staged_val) = obj.get("staged") {
                self.staged_contributions = serde_json::from_value(staged_val.clone())?;
            }
            if let Some(step_val) = obj.get("completed_step") {
                self.completed_step = serde_json::from_value(step_val.clone())?;
            }
        }
        Ok(())
    }

    fn reset(&mut self) {
        self.staged_contributions.clear();
        self.completed_step = None;
    }

    fn expected_barrier_producers(&self) -> Option<&BTreeSet<NodeId>> {
        Some(&self.expected_sources)
    }

    fn clone_box(&self) -> Box<dyn StateChannel> {
        Box::new(self.clone())
    }
}

/// Type alias for custom user-supplied binary reduction operators.
pub type BinaryReduceFn = Arc<dyn Fn(&Value, &Value) -> WorkflowResult<Value> + Send + Sync>;

/// Custom associative/commutative reducer channel `(accumulator, update) -> accumulator'`.
#[derive(Clone)]
pub struct BinaryReducerChannel {
    key: ChannelKey,
    accumulator: Option<Value>,
    initial_value: Option<Value>,
    reducer: BinaryReduceFn,
    updated_at: Option<SuperstepIndex>,
}

impl fmt::Debug for BinaryReducerChannel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("BinaryReducerChannel")
            .field("key", &self.key)
            .field("accumulator", &self.accumulator)
            .field("updated_at", &self.updated_at)
            .finish()
    }
}

impl BinaryReducerChannel {
    pub fn new<F>(key: ChannelKey, initial: Option<Value>, reducer: F) -> Self
    where
        F: Fn(&Value, &Value) -> WorkflowResult<Value> + Send + Sync + 'static,
    {
        Self {
            key,
            accumulator: initial.clone(),
            initial_value: initial,
            reducer: Arc::new(reducer),
            updated_at: None,
        }
    }
}

impl StateChannel for BinaryReducerChannel {
    fn key(&self) -> &ChannelKey {
        &self.key
    }

    fn kind(&self) -> ChannelKind {
        ChannelKind::BinaryReducer
    }

    fn is_available(&self) -> bool {
        self.accumulator.is_some()
    }

    fn read_value(&self) -> Option<Value> {
        self.accumulator.clone()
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

        let before = self.accumulator.clone();
        for write in sorted {
            self.accumulator = match &self.accumulator {
                None => Some(write.value.clone()),
                Some(current) => {
                    let next = (self.reducer)(current, &write.value).map_err(|err| {
                        ChannelError::ReducerFailed {
                            channel: self.key.as_str().to_owned(),
                            reason: err.to_string(),
                        }
                    })?;
                    Some(next)
                }
            };
        }
        let changed = self.accumulator != before;
        if changed {
            self.updated_at = Some(superstep);
        }
        Ok(changed)
    }

    fn seed_value(&mut self, value: Value) -> WorkflowResult<()> {
        self.accumulator = Some(value);
        Ok(())
    }

    fn export_checkpoint(&self) -> ChannelCheckpointEnvelope {
        ChannelCheckpointEnvelope {
            key: self.key.clone(),
            kind: ChannelKind::BinaryReducer,
            value: self.accumulator.clone(),
            updated_at_superstep: self.updated_at,
            last_writer: None,
            internal_meta: Value::Null,
        }
    }

    fn import_checkpoint(&mut self, envelope: &ChannelCheckpointEnvelope) -> WorkflowResult<()> {
        self.accumulator = envelope.value.clone();
        self.updated_at = envelope.updated_at_superstep;
        Ok(())
    }

    fn reset(&mut self) {
        self.accumulator = self.initial_value.clone();
        self.updated_at = None;
    }

    fn clone_box(&self) -> Box<dyn StateChannel> {
        Box::new(self.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn ephemeral_barrier_fires_once_all_producers_contribute_and_clears() {
        let key = ChannelKey::new("join_gate").unwrap();
        let a = NodeId::user("branch_a").unwrap();
        let b = NodeId::user("branch_b").unwrap();
        let mut expected = BTreeSet::new();
        expected.insert(a.clone());
        expected.insert(b.clone());
        let mut barrier = EphemeralBarrierChannel::new(key.clone(), expected);

        assert!(!barrier.is_available());
        barrier
            .apply_writes(
                SuperstepIndex(1),
                &[ChannelWrite::new(
                    key.clone(),
                    a,
                    json!("ok_a"),
                    SuperstepIndex(1),
                )],
            )
            .unwrap();
        assert!(!barrier.is_available());
        barrier.on_superstep_end(SuperstepIndex(1));

        barrier
            .apply_writes(
                SuperstepIndex(2),
                &[ChannelWrite::new(key, b, json!("ok_b"), SuperstepIndex(2))],
            )
            .unwrap();
        assert!(barrier.is_available());
        assert_eq!(
            barrier.read_value().unwrap(),
            json!({"branch_a": "ok_a", "branch_b": "ok_b"})
        );
        barrier.on_superstep_end(SuperstepIndex(2));
        assert!(barrier.is_available());
        barrier.on_superstep_end(SuperstepIndex(3));
        assert!(!barrier.is_available());
    }

    #[test]
    fn topic_channel_expires_messages_after_retention_window() {
        let key = ChannelKey::new("events").unwrap();
        let mut topic = TopicChannel::new(key.clone()).with_retention_supersteps(1);
        let sender = NodeId::user("emitter").unwrap();
        topic
            .apply_writes(
                SuperstepIndex(0),
                &[ChannelWrite::new(key, sender, json!("ping"), SuperstepIndex(0))],
            )
            .unwrap();
        assert_eq!(topic.read_value().unwrap(), json!(["ping"]));
        topic.on_superstep_end(SuperstepIndex(0));
        assert!(topic.is_available());
        topic.on_superstep_end(SuperstepIndex(1));
        assert!(!topic.is_available());
    }
}
