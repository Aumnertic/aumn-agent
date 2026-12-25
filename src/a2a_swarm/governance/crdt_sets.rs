//! State- and Delta-Based Set & Map CRDTs for Shared Swarm Scratchpads — `LwwRegister`,
//! `LwwElementSet` (Add-Bias / Remove-Bias), Observed-Remove `OrSet` with Compact `CausalContext`
//! Delta Synchronization, and `CrdtJsonScratchpad`.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::a2a_swarm::governance::vector_clock::{
    CausalContext, Dot, HlcTimestamp, HybridLogicalClock, ReplicaId,
};

/// Last-Writer-Wins Register (`LWW-Register`) totally ordered by [`HlcTimestamp`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LwwRegister<T> {
    value: T,
    timestamp: HlcTimestamp,
}

impl<T: Clone + PartialEq> LwwRegister<T> {
    /// Creates an initialized [`LwwRegister`].
    pub fn new(value: T, timestamp: HlcTimestamp) -> Self {
        Self { value, timestamp }
    }

    /// Current register value.
    pub fn get(&self) -> &T {
        &self.value
    }

    /// Timestamp of the winning write.
    pub fn timestamp(&self) -> &HlcTimestamp {
        &self.timestamp
    }

    /// Overwrites the register iff `timestamp > self.timestamp` (or equal value).
    /// Returns `true` if the incoming write won.
    pub fn assign(&mut self, next_value: T, timestamp: HlcTimestamp) -> bool {
        if timestamp > self.timestamp {
            self.value = next_value;
            self.timestamp = timestamp;
            true
        } else {
            false
        }
    }

    /// Idempotent, commutative, associative semilattice join (`self = max_ts(self, other)`).
    pub fn merge(&mut self, other: &Self) {
        if other.timestamp > self.timestamp {
            self.value = other.value.clone();
            self.timestamp = other.timestamp.clone();
        }
    }
}

/// Tie-breaking bias for [`LwwElementSet`] when an element's add and remove timestamps are equal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum LwwSetBias {
    /// Element is considered present when `add_ts >= remove_ts`.
    AddWins,
    /// Element is considered absent when `remove_ts >= add_ts`.
    RemoveWins,
}

/// State-based Last-Writer-Wins Element Set (`LWW-Element-Set`) maintaining separate `add` and
/// `remove` [`HlcTimestamp`] maps.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LwwElementSet<T: Ord> {
    bias: LwwSetBias,
    adds: BTreeMap<T, HlcTimestamp>,
    removes: BTreeMap<T, HlcTimestamp>,
}

impl<T: Ord + Clone> LwwElementSet<T> {
    /// Creates an empty [`LwwElementSet`] with the specified tie-breaking `bias`.
    pub fn new(bias: LwwSetBias) -> Self {
        Self {
            bias,
            adds: BTreeMap::new(),
            removes: BTreeMap::new(),
        }
    }

    /// Records an addition of `element` at `ts`.
    pub fn add(&mut self, element: T, ts: HlcTimestamp) {
        match self.adds.get_mut(&element) {
            Some(existing) if ts > *existing => *existing = ts,
            None => {
                self.adds.insert(element, ts);
            }
            _ => {}
        }
    }

    /// Records a removal of `element` at `ts`.
    pub fn remove(&mut self, element: T, ts: HlcTimestamp) {
        match self.removes.get_mut(&element) {
            Some(existing) if ts > *existing => *existing = ts,
            None => {
                self.removes.insert(element, ts);
            }
            _ => {}
        }
    }

    /// Returns `true` if `element` is currently live in the set according to `adds`, `removes`, and `bias`.
    pub fn contains(&self, element: &T) -> bool {
        let Some(add_ts) = self.adds.get(element) else {
            return false;
        };
        let Some(rem_ts) = self.removes.get(element) else {
            return true;
        };
        match self.bias {
            LwwSetBias::AddWins => add_ts >= rem_ts,
            LwwSetBias::RemoveWins => add_ts > rem_ts,
        }
    }

    /// Materializes all live elements in deterministic sorted order.
    pub fn elements(&self) -> Vec<T> {
        self.adds
            .keys()
            .filter(|elem| self.contains(elem))
            .cloned()
            .collect()
    }

    /// Count of live elements.
    pub fn len(&self) -> usize {
        self.adds.keys().filter(|elem| self.contains(elem)).count()
    }

    /// Returns `true` if zero elements are currently live.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Semilattice merge taking point-wise maximum timestamps across `adds` and `removes`.
    pub fn merge(&mut self, other: &Self) {
        for (elem, ts) in &other.adds {
            self.add(elem.clone(), ts.clone());
        }
        for (elem, ts) in &other.removes {
            self.remove(elem.clone(), ts.clone());
        }
    }

    /// Garbage-collects dead tombstones whose `add_ts` and `remove_ts` are both strictly older
    /// than the causal stability `horizon` and currently evaluate to absent.
    pub fn compact_tombstones_before(&mut self, horizon: &HlcTimestamp) -> usize {
        let dead_keys: Vec<T> = self
            .removes
            .iter()
            .filter(|(elem, rem_ts)| {
                *rem_ts < horizon
                    && !self.contains(elem)
                    && self.adds.get(*elem).is_none_or(|add_ts| add_ts < horizon)
            })
            .map(|(elem, _)| elem.clone())
            .collect();

        let count = dead_keys.len();
        for k in dead_keys {
            self.adds.remove(&k);
            self.removes.remove(&k);
        }
        count
    }
}

/// Compact wire delta emitted by [`OrSet`] mutations (`add`, `remove`, `clear`), suitable for
/// low-bandwidth incremental gossip across swarm replicas.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrSetDelta<T: Ord> {
    /// Active `(element -> causal dots)` introduced by the mutation.
    pub dot_map: BTreeMap<T, BTreeSet<Dot>>,
    /// Causal context covering all added AND observed-removed dots in this mutation.
    pub context: CausalContext,
}

impl<T: Ord> Default for OrSetDelta<T> {
    fn default() -> Self {
        Self {
            dot_map: BTreeMap::new(),
            context: CausalContext::new(),
        }
    }
}

/// Observed-Remove / Add-Wins Delta-State CRDT Set (`OR-Set`, Almeida et al.).
///
/// Concurrent `add(x)` on replica A and `remove(x)` on replica B converges deterministically to
/// `x` being **present** (`Add-Wins`), because replica B's `remove(x)` only cancels the causal
/// [`Dot`]s that B had actually observed at removal time.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OrSet<T: Ord> {
    replica: ReplicaId,
    dot_map: BTreeMap<T, BTreeSet<Dot>>,
    context: CausalContext,
}

impl<T: Ord + Clone> OrSet<T> {
    /// Creates an empty [`OrSet`] owned by `replica`.
    pub fn new(replica: impl Into<String>) -> Self {
        Self {
            replica: replica.into(),
            dot_map: BTreeMap::new(),
            context: CausalContext::new(),
        }
    }

    /// Owning replica ID.
    pub fn replica(&self) -> &str {
        &self.replica
    }

    /// Underlying compact [`CausalContext`].
    pub fn causal_context(&self) -> &CausalContext {
        &self.context
    }

    /// Adds `element` to the set, superseding any previously observed local dots for `element`
    /// with a single fresh [`Dot`], and returns the minimal [`OrSetDelta`] for gossip sync.
    pub fn add(&mut self, element: T) -> OrSetDelta<T> {
        let mut delta_ctx = CausalContext::new();
        if let Some(old_dots) = self.dot_map.remove(&element) {
            for d in old_dots {
                delta_ctx.insert_dot(d);
            }
        }

        let fresh_dot = self.context.next_dot(&self.replica);
        delta_ctx.insert_dot(fresh_dot.clone());

        let single_set = BTreeSet::from([fresh_dot]);
        self.dot_map.insert(element.clone(), single_set.clone());

        let mut delta_map = BTreeMap::new();
        delta_map.insert(element, single_set);
        OrSetDelta {
            dot_map: delta_map,
            context: delta_ctx,
        }
    }

    /// Removes all currently observed dots of `element` and returns a compact removal [`OrSetDelta`].
    pub fn remove(&mut self, element: &T) -> OrSetDelta<T> {
        let mut delta_ctx = CausalContext::new();
        if let Some(observed_dots) = self.dot_map.remove(element) {
            for d in observed_dots {
                delta_ctx.insert_dot(d);
            }
        }
        OrSetDelta {
            dot_map: BTreeMap::new(),
            context: delta_ctx,
        }
    }

    /// Clears all currently observed elements and returns a single removal [`OrSetDelta`].
    pub fn clear(&mut self) -> OrSetDelta<T> {
        let mut delta_ctx = CausalContext::new();
        let drained = std::mem::take(&mut self.dot_map);
        for (_, dots) in drained {
            for d in dots {
                delta_ctx.insert_dot(d);
            }
        }
        OrSetDelta {
            dot_map: BTreeMap::new(),
            context: delta_ctx,
        }
    }

    /// Returns `true` if `element` has at least one live unremoved [`Dot`].
    pub fn contains(&self, element: &T) -> bool {
        self.dot_map.get(element).is_some_and(|s| !s.is_empty())
    }

    /// Materializes all live elements in deterministic sorted order.
    pub fn elements(&self) -> Vec<T> {
        self.dot_map
            .iter()
            .filter(|(_, dots)| !dots.is_empty())
            .map(|(k, _)| k.clone())
            .collect()
    }

    /// Number of live elements.
    pub fn len(&self) -> usize {
        self.dot_map
            .values()
            .filter(|dots| !dots.is_empty())
            .count()
    }

    /// Returns `true` if the set contains zero live elements.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Applies an incremental [`OrSetDelta`] (commutative, associative, and idempotent across
    /// arbitrary network reorderings and duplicates).
    pub fn apply_delta(&mut self, delta: &OrSetDelta<T>) {
        self.join_dot_store(&delta.dot_map, &delta.context);
    }

    /// Full state-based semilattice merge with another [`OrSet`] replica.
    pub fn merge(&mut self, other: &Self) {
        self.join_dot_store(&other.dot_map, &other.context);
    }

    /// Exports the full state as an [`OrSetDelta`] for anti-entropy synchronization.
    pub fn export_full_delta(&self) -> OrSetDelta<T> {
        OrSetDelta {
            dot_map: self.dot_map.clone(),
            context: self.context.clone(),
        }
    }

    fn join_dot_store(
        &mut self,
        other_map: &BTreeMap<T, BTreeSet<Dot>>,
        other_ctx: &CausalContext,
    ) {
        let mut all_keys: BTreeSet<T> = self.dot_map.keys().cloned().collect();
        for k in other_map.keys() {
            all_keys.insert(k.clone());
        }

        let mut merged_map = BTreeMap::new();
        for key in all_keys {
            let mut surviving = BTreeSet::new();

            if let Some(self_dots) = self.dot_map.get(&key) {
                let other_dots = other_map.get(&key);
                for d in self_dots {
                    // Retain `d` if present in `other`, OR if `other` has never causally seen `d`.
                    if other_dots.is_some_and(|od| od.contains(d)) || !other_ctx.contains(d) {
                        surviving.insert(d.clone());
                    }
                }
            }

            if let Some(other_dots) = other_map.get(&key) {
                let self_dots = self.dot_map.get(&key);
                for d in other_dots {
                    // Retain `d` from `other` if already in `self`, OR if `self` has never seen `d`.
                    if self_dots.is_some_and(|sd| sd.contains(d)) || !self.context.contains(d) {
                        surviving.insert(d.clone());
                    }
                }
            }

            if !surviving.is_empty() {
                merged_map.insert(key, surviving);
            }
        }

        self.dot_map = merged_map;
        self.context.merge(other_ctx);
    }
}

/// Shared Multi-Agent JSON Key-Value Scratchpad combining an Add-Wins [`OrSet`] key directory
/// with per-key [`LwwRegister<Value>`] cells driven by a local [`HybridLogicalClock`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CrdtJsonScratchpad {
    clock: HybridLogicalClock,
    live_keys: OrSet<String>,
    registers: BTreeMap<String, LwwRegister<Value>>,
}

impl CrdtJsonScratchpad {
    /// Creates a new [`CrdtJsonScratchpad`] for `replica` seeded at `initial_wall_ms`.
    pub fn new(replica: impl Into<String>, initial_wall_ms: i64) -> Self {
        let rep = replica.into();
        Self {
            clock: HybridLogicalClock::new(rep.clone(), initial_wall_ms),
            live_keys: OrSet::new(rep),
            registers: BTreeMap::new(),
        }
    }

    /// Inserts or updates `key` with JSON `value` at `physical_now_ms`.
    pub fn put(&mut self, key: impl Into<String>, value: Value, physical_now_ms: i64) {
        let k = key.into();
        let ts = self.clock.tick(physical_now_ms);
        let _ = self.live_keys.add(k.clone());
        match self.registers.get_mut(&k) {
            Some(reg) => {
                reg.assign(value, ts);
            }
            None => {
                self.registers.insert(k, LwwRegister::new(value, ts));
            }
        }
    }

    /// Observed-removes `key` from the live keyset (concurrent `put` on another replica still wins!).
    pub fn delete(&mut self, key: &str) {
        let _ = self.live_keys.remove(&key.to_owned());
    }

    /// Reads `key` iff it is currently live in the [`OrSet`] key directory.
    pub fn get(&self, key: &str) -> Option<&Value> {
        let key_owned = key.to_owned();
        if !self.live_keys.contains(&key_owned) {
            return None;
        }
        self.registers.get(key).map(LwwRegister::get)
    }

    /// Materializes all live `(key, Value)` pairs as a sorted `BTreeMap`.
    pub fn snapshot_map(&self) -> BTreeMap<String, Value> {
        let mut out = BTreeMap::new();
        for k in self.live_keys.elements() {
            if let Some(reg) = self.registers.get(&k) {
                out.insert(k, reg.get().clone());
            }
        }
        out
    }

    /// Merges state from a peer [`CrdtJsonScratchpad`] and witnesses its latest HLC timestamp.
    pub fn merge(&mut self, other: &Self, physical_now_ms: i64) {
        self.live_keys.merge(&other.live_keys);
        for (k, other_reg) in &other.registers {
            let _ = self.clock.witness(other_reg.timestamp(), physical_now_ms);
            match self.registers.get_mut(k) {
                Some(local_reg) => local_reg.merge(other_reg),
                None => {
                    self.registers.insert(k.clone(), other_reg.clone());
                }
            }
        }
    }
}
