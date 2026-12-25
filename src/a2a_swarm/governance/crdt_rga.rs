//! Replicated Growable Array (`RgaSequence<T>` & `RgaTextScratchpad`) — Collaborative Ordered
//! List and Text CRDT with Causal Left-Origin Anchoring, Deterministic Sibling Ordering,
//! Out-of-Order Pending Operation Buffering, and Causal Tombstone Garbage Collection.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::governance::vector_clock::{HlcTimestamp, HybridLogicalClock};

/// Globally unique immutable identifier of an RGA sequence vertex (`HlcTimestamp`).
pub type RgaVertexId = HlcTimestamp;

/// Atomic operation emitted by [`RgaSequence`] mutations for operation/delta replication.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum RgaOp<T> {
    /// Inserts `value` with unique `vertex_id` immediately to the right of `origin_left`
    /// (`None` = inserted at the head of the sequence).
    Insert {
        /// Unique causal timestamp identifying the new vertex.
        vertex_id: RgaVertexId,
        /// Left anchor vertex that was visible at the insertion site (`None` for head).
        origin_left: Option<RgaVertexId>,
        /// Element payload.
        value: T,
    },
    /// Marks `target_id` deleted with `tombstone_ts` (preserving anchor geometry for concurrent inserts).
    Delete {
        /// Vertex being tombstoned.
        target_id: RgaVertexId,
        /// Timestamp when deletion occurred.
        tombstone_ts: HlcTimestamp,
    },
}

/// Internal vertex node inside an [`RgaSequence`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RgaVertex<T> {
    /// Unique vertex timestamp ID.
    pub id: RgaVertexId,
    /// Causal left anchor at insertion time (`None` = head).
    pub origin_left: Option<RgaVertexId>,
    /// Stored element payload.
    pub value: T,
    /// Highest deletion timestamp if tombstoned (`None` = visible).
    pub tombstone: Option<HlcTimestamp>,
}

impl<T> RgaVertex<T> {
    /// Returns `true` if this vertex has not been deleted.
    pub const fn is_visible(&self) -> bool {
        self.tombstone.is_none()
    }
}

/// Roh et al. Replicated Growable Array (`RGA`) ordered list CRDT.
///
/// Concurrent insertions sharing the same `origin_left` anchor are ordered by **descending**
/// `RgaVertexId` (`higher timestamp comes first`), and each vertex carries its causal right-hand
/// subtree immediately after it — guaranteeing strong eventual consistency (commutativity,
/// associativity, idempotence) and non-interleaving block insertions across all replicas!
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RgaSequence<T> {
    clock: HybridLogicalClock,
    /// Ordered sequence of all integrated vertices (both visible and tombstoned).
    sequence: Vec<RgaVertex<T>>,
    /// Fast membership lookup of integrated vertex IDs.
    known_ids: BTreeSet<RgaVertexId>,
    /// Out-of-order `Insert` operations waiting for their `origin_left` anchor to arrive.
    pending_inserts: BTreeMap<RgaVertexId, Vec<(RgaVertexId, T)>>,
    /// Out-of-order `Delete` tombstones that arrived before their target `Insert` arrived.
    pending_deletes: BTreeMap<RgaVertexId, HlcTimestamp>,
}

impl<T: Clone + PartialEq> RgaSequence<T> {
    /// Creates an empty [`RgaSequence`] for `replica` initialized at `initial_wall_ms`.
    pub fn new(replica: impl Into<String>, initial_wall_ms: i64) -> Self {
        Self {
            clock: HybridLogicalClock::new(replica, initial_wall_ms),
            sequence: Vec::new(),
            known_ids: BTreeSet::new(),
            pending_inserts: BTreeMap::new(),
            pending_deletes: BTreeMap::new(),
        }
    }

    /// Replica ID of this RGA instance.
    pub fn replica(&self) -> &str {
        self.clock.replica()
    }

    /// Number of currently visible (non-tombstoned) elements.
    pub fn visible_len(&self) -> usize {
        self.sequence.iter().filter(|v| v.is_visible()).count()
    }

    /// Total vertices stored including tombstones.
    pub fn total_vertex_count(&self) -> usize {
        self.sequence.len()
    }

    /// Returns `true` if there are zero visible elements.
    pub fn is_empty(&self) -> bool {
        self.visible_len() == 0
    }

    /// Materializes all visible elements in sequence order.
    pub fn to_vec(&self) -> Vec<T> {
        self.sequence
            .iter()
            .filter(|v| v.is_visible())
            .map(|v| v.value.clone())
            .collect()
    }

    /// Inserts `value` at zero-based `visible_index` (`0..=visible_len()`) and returns the
    /// replicate-ready [`RgaOp::Insert`].
    pub fn insert_at(
        &mut self,
        visible_index: usize,
        value: T,
        physical_now_ms: i64,
    ) -> A2aResult<RgaOp<T>> {
        let origin_left = if visible_index == 0 {
            None
        } else {
            let anchor = self
                .nth_visible_vertex(visible_index - 1)
                .ok_or_else(|| {
                    A2aError::Governance(format!(
                        "RGA insert_at index {visible_index} out of bounds (visible_len={})",
                        self.visible_len()
                    ))
                })?;
            Some(anchor.id.clone())
        };

        let vertex_id = self.clock.tick(physical_now_ms);
        let op = RgaOp::Insert {
            vertex_id,
            origin_left,
            value,
        };
        self.apply_op(op.clone(), physical_now_ms);
        Ok(op)
    }

    /// Deletes the visible element at zero-based `visible_index` (`0..visible_len()`) and returns
    /// the replicate-ready [`RgaOp::Delete`].
    pub fn delete_at(
        &mut self,
        visible_index: usize,
        physical_now_ms: i64,
    ) -> A2aResult<RgaOp<T>> {
        let target_id = self
            .nth_visible_vertex(visible_index)
            .ok_or_else(|| {
                A2aError::Governance(format!(
                    "RGA delete_at index {visible_index} out of bounds (visible_len={})",
                    self.visible_len()
                ))
            })?
            .id
            .clone();

        let tombstone_ts = self.clock.tick(physical_now_ms);
        let op = RgaOp::Delete {
            target_id,
            tombstone_ts,
        };
        self.apply_op(op.clone(), physical_now_ms);
        Ok(op)
    }

    /// Applies an [`RgaOp`] (local or remote). Completely idempotent and resilient to out-of-order
    /// causal delivery: inserts arriving before their `origin_left` anchor and deletes arriving
    /// before their target insert are buffered and drained automatically as soon as anchors arrive!
    pub fn apply_op(&mut self, op: RgaOp<T>, physical_now_ms: i64) {
        match op {
            RgaOp::Insert {
                vertex_id,
                origin_left,
                value,
            } => {
                let _ = self.clock.witness(&vertex_id, physical_now_ms);
                if self.known_ids.contains(&vertex_id) {
                    return;
                }
                if let Some(ref anchor) = origin_left
                    && !self.known_ids.contains(anchor)
                {
                    let list = self.pending_inserts.entry(anchor.clone()).or_default();
                    if !list.iter().any(|(id, _)| id == &vertex_id) {
                        list.push((vertex_id, value));
                    }
                    return;
                }
                self.integrate_ready_vertex(vertex_id, origin_left, value);
            }
            RgaOp::Delete {
                target_id,
                tombstone_ts,
            } => {
                let _ = self.clock.witness(&tombstone_ts, physical_now_ms);
                if let Some(vertex) = self.sequence.iter_mut().find(|v| v.id == target_id) {
                    update_tombstone(&mut vertex.tombstone, tombstone_ts);
                } else {
                    match self.pending_deletes.get_mut(&target_id) {
                        Some(existing) if tombstone_ts > *existing => *existing = tombstone_ts,
                        None => {
                            self.pending_deletes.insert(target_id, tombstone_ts);
                        }
                        _ => {}
                    }
                }
            }
        }
    }

    /// Exports all vertices and tombstones as a causally ordered [`Vec<RgaOp<T>>`] log.
    pub fn export_ops(&self) -> Vec<RgaOp<T>> {
        let mut ops = Vec::with_capacity(self.sequence.len() * 2);
        for v in &self.sequence {
            ops.push(RgaOp::Insert {
                vertex_id: v.id.clone(),
                origin_left: v.origin_left.clone(),
                value: v.value.clone(),
            });
            if let Some(ref ts) = v.tombstone {
                ops.push(RgaOp::Delete {
                    target_id: v.id.clone(),
                    tombstone_ts: ts.clone(),
                });
            }
        }
        ops
    }

    /// Full state-based merge with a remote [`RgaSequence`] replica.
    pub fn merge(&mut self, other: &Self, physical_now_ms: i64) {
        for op in other.export_ops() {
            self.apply_op(op, physical_now_ms);
        }
    }

    /// Purges tombstoned leaf vertices (vertices with `tombstone < causal_stability_horizon` that
    /// are NOT referenced as `origin_left` by any surviving vertex or pending buffer).
    /// Returns the number of tombstones safely reclaimed.
    pub fn gc_stable_tombstones(&mut self, causal_stability_horizon: &HlcTimestamp) -> usize {
        let mut referenced_anchors: BTreeSet<RgaVertexId> = self
            .sequence
            .iter()
            .filter_map(|v| v.origin_left.clone())
            .collect();
        for k in self.pending_inserts.keys() {
            referenced_anchors.insert(k.clone());
        }

        let before = self.sequence.len();
        let mut removed_ids = Vec::new();
        self.sequence.retain(|v| {
            let can_drop = v
                .tombstone
                .as_ref()
                .is_some_and(|ts| ts < causal_stability_horizon)
                && v.id < *causal_stability_horizon
                && !referenced_anchors.contains(&v.id);
            if can_drop {
                removed_ids.push(v.id.clone());
                false
            } else {
                true
            }
        });
        for id in &removed_ids {
            self.known_ids.remove(id);
        }
        before - self.sequence.len()
    }

    fn nth_visible_vertex(&self, visible_idx: usize) -> Option<&RgaVertex<T>> {
        self.sequence
            .iter()
            .filter(|v| v.is_visible())
            .nth(visible_idx)
    }

    fn integrate_ready_vertex(
        &mut self,
        vertex_id: RgaVertexId,
        origin_left: Option<RgaVertexId>,
        value: T,
    ) {
        let mut queue = std::collections::VecDeque::new();
        queue.push_back((vertex_id, origin_left, value));

        while let Some((vid, o_left, val)) = queue.pop_front() {
            if self.known_ids.contains(&vid) {
                continue;
            }
            let start_pos = match &o_left {
                None => 0,
                Some(anchor_id) => self
                    .sequence
                    .iter()
                    .position(|v| &v.id == anchor_id)
                    .map_or(self.sequence.len(), |idx| idx + 1),
            };

            // RGA tree-order scan: skip rightward past any existing right-siblings (and their
            // descendants!) whose `id > vid`. Because every descendant of a vertex `w` was created
            // causally after `w`, every descendant of `w` automatically satisfies `desc.id > w.id > vid`!
            // Thus scanning while `self.sequence[pos].id > vid` places `vid` at the exact unique
            // RGA tree pre-order position regardless of op arrival permutation!
            let mut insert_pos = start_pos;
            while insert_pos < self.sequence.len() && self.sequence[insert_pos].id > vid {
                insert_pos += 1;
            }

            let tombstone = self.pending_deletes.remove(&vid);
            self.sequence.insert(
                insert_pos,
                RgaVertex {
                    id: vid.clone(),
                    origin_left: o_left,
                    value: val,
                    tombstone,
                },
            );
            self.known_ids.insert(vid.clone());

            if let Some(waiting_children) = self.pending_inserts.remove(&vid) {
                for (child_id, child_val) in waiting_children {
                    queue.push_back((child_id, Some(vid.clone()), child_val));
                }
            }
        }
    }
}

fn update_tombstone(slot: &mut Option<HlcTimestamp>, incoming: HlcTimestamp) {
    match slot {
        Some(existing) if incoming > *existing => *existing = incoming,
        None => *slot = Some(incoming),
        _ => {}
    }
}

/// Collaborative UTF-8 Text Scratchpad built atop [`RgaSequence<char>`] for conflict-free
/// concurrent markdown/code/plan editing across multiple swarm agents.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RgaTextScratchpad {
    inner: RgaSequence<char>,
}

impl RgaTextScratchpad {
    /// Creates an empty [`RgaTextScratchpad`] for `replica`.
    pub fn new(replica: impl Into<String>, initial_wall_ms: i64) -> Self {
        Self {
            inner: RgaSequence::new(replica, initial_wall_ms),
        }
    }

    /// Renders the current visible UTF-8 string.
    pub fn text(&self) -> String {
        self.inner.to_vec().into_iter().collect()
    }

    /// Character length (Unicode scalar count) of the visible document.
    pub fn char_len(&self) -> usize {
        self.inner.visible_len()
    }

    /// Inserts a multi-character `snippet` starting at `char_offset` (`0..=char_len()`) and
    /// returns the emitted [`RgaOp<char>`] sequence.
    pub fn insert_str(
        &mut self,
        char_offset: usize,
        snippet: &str,
        physical_now_ms: i64,
    ) -> A2aResult<Vec<RgaOp<char>>> {
        let mut ops = Vec::with_capacity(snippet.chars().count());
        for (delta_idx, ch) in snippet.chars().enumerate() {
            let op = self
                .inner
                .insert_at(char_offset + delta_idx, ch, physical_now_ms)?;
            ops.push(op);
        }
        Ok(ops)
    }

    /// Deletes `char_count` visible characters starting at `char_offset`.
    pub fn delete_range(
        &mut self,
        char_offset: usize,
        char_count: usize,
        physical_now_ms: i64,
    ) -> A2aResult<Vec<RgaOp<char>>> {
        let mut ops = Vec::with_capacity(char_count);
        for _ in 0..char_count {
            ops.push(self.inner.delete_at(char_offset, physical_now_ms)?);
        }
        Ok(ops)
    }

    /// Applies remote character operations in any delivery order.
    pub fn apply_ops<I>(&mut self, ops: I, physical_now_ms: i64)
    where
        I: IntoIterator<Item = RgaOp<char>>,
    {
        for op in ops {
            self.inner.apply_op(op, physical_now_ms);
        }
    }

    /// Merges state from a peer [`RgaTextScratchpad`].
    pub fn merge(&mut self, other: &Self, physical_now_ms: i64) {
        self.inner.merge(&other.inner, physical_now_ms);
    }

    /// Underlying [`RgaSequence<char>`].
    pub fn sequence(&self) -> &RgaSequence<char> {
        &self.inner
    }
}
