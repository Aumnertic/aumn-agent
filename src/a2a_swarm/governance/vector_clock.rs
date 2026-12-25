//! Causality, Vector Clocks, Hybrid Logical Clocks (HLC), and Compact Interval `CausalContext`
//! Dot-Clouds for State- & Delta-Based Swarm CRDT Scratchpads.

use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

/// Unique logical replica identifier of an agent participating in CRDT state synchronization.
pub type ReplicaId = String;

/// Partial causal ordering relation between two distributed events or vector clocks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum CausalRelation {
    /// Identical causal histories (`V1 == V2`).
    Equal,
    /// `self` causally preceded `other` (`self < other`).
    HappenedBefore,
    /// `self` causally succeeded `other` (`self > other`).
    HappenedAfter,
    /// Independent concurrent mutations (`self || other`) requiring deterministic conflict resolution.
    Concurrent,
}

/// Classic Fidge / Mattern `VectorClock` tracking per-replica logical counters.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VectorClock {
    entries: BTreeMap<ReplicaId, u64>,
}

impl VectorClock {
    /// Creates an empty zero-initialized [`VectorClock`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Reads the logical counter observed for `replica` (`0` if unseen).
    pub fn get(&self, replica: &str) -> u64 {
        self.entries.get(replica).copied().unwrap_or(0)
    }

    /// Advances `replica`'s counter by 1 and returns the newly generated [`Dot`].
    pub fn increment(&mut self, replica: impl Into<String>) -> Dot {
        let rep = replica.into();
        let next = self.get(&rep).saturating_add(1);
        self.entries.insert(rep.clone(), next);
        Dot {
            replica: rep,
            seq: next,
        }
    }

    /// Point-wise maximum (`join` semilattice merge) with `other`.
    pub fn merge(&mut self, other: &Self) {
        for (rep, &seq) in &other.entries {
            let slot = self.entries.entry(rep.clone()).or_insert(0);
            if seq > *slot {
                *slot = seq;
            }
        }
    }

    /// Returns `true` if `self` has observed every event in `other` (`forall r: self[r] >= other[r]`).
    pub fn dominates(&self, other: &Self) -> bool {
        other
            .entries
            .iter()
            .all(|(rep, &seq)| self.get(rep) >= seq)
    }

    /// Compares partial causal order between `self` and `other`.
    pub fn compare_causal(&self, other: &Self) -> CausalRelation {
        let self_dom = self.dominates(other);
        let other_dom = other.dominates(self);
        match (self_dom, other_dom) {
            (true, true) => CausalRelation::Equal,
            (false, true) => CausalRelation::HappenedBefore,
            (true, false) => CausalRelation::HappenedAfter,
            (false, false) => CausalRelation::Concurrent,
        }
    }

    /// Iterates over `(ReplicaId, counter)` entries.
    pub fn iter(&self) -> impl Iterator<Item = (&ReplicaId, &u64)> {
        self.entries.iter()
    }
}

/// Kulkarni et al. Hybrid Logical Clock (`HLC`) timestamp combining physical wall-clock
/// milliseconds, a monotonic logical tie-breaker counter, and deterministic `replica_id`.
///
/// Forms a strict total order (`Ord`) consistent with causal happens-before (`e1 -> e2 => ts(e1) < ts(e2)`).
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct HlcTimestamp {
    /// Physical or causally advanced epoch milliseconds.
    pub wall_ms: i64,
    /// Logical counter breaking ties within the same `wall_ms`.
    pub logical: u32,
    /// Originating replica ID breaking simultaneous ties across concurrent agents.
    pub replica: ReplicaId,
}

impl Ord for HlcTimestamp {
    fn cmp(&self, other: &Self) -> Ordering {
        self.wall_ms
            .cmp(&other.wall_ms)
            .then_with(|| self.logical.cmp(&other.logical))
            .then_with(|| self.replica.cmp(&other.replica))
    }
}

impl PartialOrd for HlcTimestamp {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Local Hybrid Logical Clock generator maintaining monotonic causal timestamps for a replica.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HybridLogicalClock {
    replica: ReplicaId,
    last_wall_ms: i64,
    logical: u32,
    max_drift_ms: i64,
}

impl HybridLogicalClock {
    /// Creates a new [`HybridLogicalClock`] for `replica` with `max_drift_ms` sanity bound.
    pub fn new(replica: impl Into<String>, initial_wall_ms: i64) -> Self {
        Self {
            replica: replica.into(),
            last_wall_ms: initial_wall_ms.max(0),
            logical: 0,
            max_drift_ms: 60_000,
        }
    }

    /// Replica identifier.
    pub fn replica(&self) -> &str {
        &self.replica
    }

    /// Generates a fresh local [`HlcTimestamp`] strictly greater than all previously issued or
    /// witnessed timestamps on this replica.
    pub fn tick(&mut self, physical_now_ms: i64) -> HlcTimestamp {
        if physical_now_ms > self.last_wall_ms {
            self.last_wall_ms = physical_now_ms;
            self.logical = 0;
        } else {
            self.logical = self.logical.saturating_add(1);
        }
        HlcTimestamp {
            wall_ms: self.last_wall_ms,
            logical: self.logical,
            replica: self.replica.clone(),
        }
    }

    /// Updates local clock state upon receiving a remote [`HlcTimestamp`] and emits the merged event timestamp.
    pub fn witness(&mut self, remote: &HlcTimestamp, physical_now_ms: i64) -> HlcTimestamp {
        let clamped_remote_ms = remote
            .wall_ms
            .min(physical_now_ms.saturating_add(self.max_drift_ms));
        let prev_l = self.last_wall_ms;
        let max_wall = prev_l.max(clamped_remote_ms).max(physical_now_ms);

        if max_wall == prev_l && max_wall == clamped_remote_ms {
            self.logical = self.logical.max(remote.logical).saturating_add(1);
        } else if max_wall == prev_l {
            self.logical = self.logical.saturating_add(1);
        } else if max_wall == clamped_remote_ms {
            self.logical = remote.logical.saturating_add(1);
        } else {
            self.logical = 0;
        }
        self.last_wall_ms = max_wall;

        HlcTimestamp {
            wall_ms: self.last_wall_ms,
            logical: self.logical,
            replica: self.replica.clone(),
        }
    }
}

/// Unique causal event identifier `(replica, sequence_number)` used in delta-CRDT dot stores.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct Dot {
    /// Originating replica ID.
    pub replica: ReplicaId,
    /// 1-indexed monotonic per-replica event sequence number.
    pub seq: u64,
}

impl Dot {
    /// Creates a new [`Dot`].
    pub fn new(replica: impl Into<String>, seq: u64) -> Self {
        Self {
            replica: replica.into(),
            seq,
        }
    }
}

/// Compact causal dot-cloud (Almeida et al. Delta-State CRDTs) compressing contiguous `1..=n`
/// prefixes into a [`VectorClock`] while storing out-of-order delta arrivals in `detached_dots`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CausalContext {
    contiguous_prefix: VectorClock,
    detached_dots: BTreeSet<Dot>,
}

impl CausalContext {
    /// Creates an empty [`CausalContext`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Generates the next local [`Dot`] for `replica`, records it, and compacts any contiguous gap.
    pub fn next_dot(&mut self, replica: impl Into<String>) -> Dot {
        let rep = replica.into();
        let mut candidate = self.contiguous_prefix.get(&rep).saturating_add(1);
        while self
            .detached_dots
            .contains(&Dot::new(rep.clone(), candidate))
        {
            candidate = candidate.saturating_add(1);
        }
        let dot = Dot::new(rep, candidate);
        self.insert_dot(dot.clone());
        dot
    }

    /// Returns `true` if `dot` has already been causally observed.
    pub fn contains(&self, dot: &Dot) -> bool {
        if dot.seq == 0 {
            return true;
        }
        self.contiguous_prefix.get(&dot.replica) >= dot.seq || self.detached_dots.contains(dot)
    }

    /// Records a single [`Dot`] and compacts contiguous sequences into `contiguous_prefix`.
    pub fn insert_dot(&mut self, dot: Dot) {
        if dot.seq == 0 || self.contains(&dot) {
            return;
        }
        self.detached_dots.insert(dot.clone());
        self.compact_replica(&dot.replica);
    }

    /// Semilattice join (`self = self ∪ other`) with automatic prefix compaction.
    pub fn merge(&mut self, other: &Self) {
        self.contiguous_prefix.merge(&other.contiguous_prefix);
        for d in &other.detached_dots {
            if !self.contains(d) {
                self.detached_dots.insert(d.clone());
            }
        }
        let affected_replicas: Vec<String> = self
            .detached_dots
            .iter()
            .map(|d| d.replica.clone())
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        for rep in affected_replicas {
            self.compact_replica(&rep);
        }
    }

    /// Number of non-compacted out-of-order dots currently buffered.
    pub fn detached_dot_count(&self) -> usize {
        self.detached_dots.len()
    }

    /// Contiguous causal frontier vector clock.
    pub fn frontier(&self) -> &VectorClock {
        &self.contiguous_prefix
    }

    fn compact_replica(&mut self, replica: &str) {
        loop {
            let next_expected = self.contiguous_prefix.get(replica).saturating_add(1);
            let probe = Dot::new(replica, next_expected);
            if self.detached_dots.remove(&probe) {
                let _ = self.contiguous_prefix.increment(replica);
            } else {
                break;
            }
        }
        // Drop any detached dots already subsumed by a merged higher prefix.
        let high = self.contiguous_prefix.get(replica);
        self.detached_dots
            .retain(|d| d.replica != replica || d.seq > high);
    }
}
