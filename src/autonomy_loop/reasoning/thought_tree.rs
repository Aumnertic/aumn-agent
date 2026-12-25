use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::domain::TaskSignature;
use crate::autonomy_loop::htn::world_state::WorldState;
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Dense arena index addressing a `ThoughtNode` inside a `ThoughtTree`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ThoughtNodeId(pub usize);

impl fmt::Display for ThoughtNodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "T{}", self.0)
    }
}

/// Search status of a thought node in Tree-of-Thoughts or MCTS exploration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThoughtStatus {
    Open,
    Expanded,
    GoalReached,
    Pruned,
    DeadEnd,
}

/// Concrete reasoning step and candidate operator proposed at a `ThoughtNode`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReasoningActionProposal {
    pub label: String,
    pub rationale: String,
    pub proposed_task: Option<TaskSignature>,
    pub prior_probability: f64,
    pub estimated_cost: f64,
    pub tags: Vec<String>,
}

impl ReasoningActionProposal {
    pub fn new(
        label: impl Into<String>,
        rationale: impl Into<String>,
        proposed_task: Option<TaskSignature>,
        prior_probability: f64,
    ) -> Self {
        Self {
            label: label.into(),
            rationale: rationale.into(),
            proposed_task,
            prior_probability: prior_probability.clamp(1e-6, 1.0),
            estimated_cost: 1.0,
            tags: Vec::new(),
        }
    }

    pub fn with_cost(mut self, cost: f64) -> Self {
        self.estimated_cost = cost.max(0.0);
        self
    }

    pub fn with_tag(mut self, tag: impl Into<String>) -> Self {
        self.tags.push(tag.into());
        self
    }

    /// Normalized token set used for diversity scoring across sibling beam candidates.
    pub fn token_set(&self) -> BTreeSet<String> {
        let mut tokens = BTreeSet::new();
        for part in self
            .label
            .split(|c: char| !c.is_ascii_alphanumeric() && c != '_')
            .chain(
                self.rationale
                    .split(|c: char| !c.is_ascii_alphanumeric() && c != '_'),
            )
        {
            let lower = part.trim().to_ascii_lowercase();
            if lower.len() >= 2 {
                tokens.insert(lower);
            }
        }
        if let Some(sig) = &self.proposed_task {
            tokens.insert(sig.to_string().to_ascii_lowercase());
        }
        tokens
    }
}

/// Node stored inside the arena-backed `ThoughtTree`, supporting both Beam/BFS ToT and MCTS statistics.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThoughtNode {
    pub id: ThoughtNodeId,
    pub parent: Option<ThoughtNodeId>,
    pub depth: usize,
    pub proposal: Option<ReasoningActionProposal>,
    pub state_snapshot: WorldState,
    pub state_fingerprint: String,
    pub status: ThoughtStatus,
    pub children: Vec<ThoughtNodeId>,
    pub heuristic_value: f64,
    pub uncertainty: f64,
    pub visit_count: u64,
    pub total_value: f64,
    pub max_value: f64,
    pub virtual_loss: f64,
    pub constraints_injected: Vec<String>,
}

impl ThoughtNode {
    /// Mean action-value estimate `Q(s, a)` from MCTS rollouts, falling back to `heuristic_value` when unvisited.
    pub fn mean_value(&self) -> f64 {
        if self.visit_count == 0 {
            self.heuristic_value
        } else {
            self.total_value / (self.visit_count as f64)
        }
    }

    /// Effective value penalized by active virtual losses during parallel MCTS selection.
    pub fn virtual_adjusted_mean(&self) -> f64 {
        let effective_visits = (self.visit_count as f64) + self.virtual_loss;
        if effective_visits <= 1e-9 {
            self.heuristic_value
        } else {
            (self.total_value - self.virtual_loss) / effective_visits
        }
    }

    pub fn prior_prob(&self) -> f64 {
        self.proposal
            .as_ref()
            .map_or(1.0, |p| p.prior_probability)
    }
}

/// Transposition cache record mapping a canonical `WorldState` fingerprint to its best discovered node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TranspositionEntry {
    pub canonical_node: ThoughtNodeId,
    pub best_depth: usize,
    pub best_score: f64,
    pub hit_count: usize,
}

/// Structural summary statistics across an explored `ThoughtTree`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThoughtTreeStats {
    pub total_nodes: usize,
    pub max_depth_reached: usize,
    pub open_leaves: usize,
    pub pruned_nodes: usize,
    pub goal_nodes: usize,
    pub transposition_hits: usize,
    pub avg_branching_factor: f64,
}

/// Arena-allocated Thought Tree supporting Tree-of-Thoughts Beam/BFS and MCTS exploration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ThoughtTree {
    arena: Vec<ThoughtNode>,
    transpositions: BTreeMap<String, TranspositionEntry>,
    total_transposition_hits: usize,
}

impl ThoughtTree {
    /// Creates a new `ThoughtTree` rooted at `initial_state`.
    pub fn new(initial_state: WorldState, root_heuristic: f64) -> Self {
        let fp = initial_state.fingerprint();
        let root_id = ThoughtNodeId(0);
        let root = ThoughtNode {
            id: root_id,
            parent: None,
            depth: 0,
            proposal: None,
            state_snapshot: initial_state,
            state_fingerprint: fp.clone(),
            status: ThoughtStatus::Open,
            children: Vec::new(),
            heuristic_value: root_heuristic.clamp(0.0, 1.0),
            uncertainty: 0.5,
            visit_count: 0,
            total_value: 0.0,
            max_value: root_heuristic.clamp(0.0, 1.0),
            virtual_loss: 0.0,
            constraints_injected: Vec::new(),
        };
        let mut transpositions = BTreeMap::new();
        transpositions.insert(
            fp,
            TranspositionEntry {
                canonical_node: root_id,
                best_depth: 0,
                best_score: root.heuristic_value,
                hit_count: 0,
            },
        );
        Self {
            arena: vec![root],
            transpositions,
            total_transposition_hits: 0,
        }
    }

    pub fn root_id(&self) -> ThoughtNodeId {
        ThoughtNodeId(0)
    }

    pub fn len(&self) -> usize {
        self.arena.len()
    }

    pub fn is_empty(&self) -> bool {
        self.arena.is_empty()
    }

    pub fn get(&self, id: ThoughtNodeId) -> Option<&ThoughtNode> {
        self.arena.get(id.0)
    }

    pub fn get_mut(&mut self, id: ThoughtNodeId) -> Option<&mut ThoughtNode> {
        self.arena.get_mut(id.0)
    }

    pub fn nodes(&self) -> &[ThoughtNode] {
        &self.arena
    }

    pub fn lookup_transposition(&self, fingerprint: &str) -> Option<&TranspositionEntry> {
        self.transpositions.get(fingerprint)
    }

    /// Appends a child thought under `parent_id`. If `deduplicate_states` is true and an equal or
    /// shallower state with `>= heuristic_value` already exists, marks the duplicate `Pruned` or skips insertion.
    pub fn add_child(
        &mut self,
        parent_id: ThoughtNodeId,
        proposal: ReasoningActionProposal,
        next_state: WorldState,
        heuristic_value: f64,
        uncertainty: f64,
        deduplicate_states: bool,
    ) -> AutonomyResult<Option<ThoughtNodeId>> {
        let parent_depth = self
            .arena
            .get(parent_id.0)
            .ok_or_else(|| AutonomyError::NodeNotFound(parent_id.to_string()))?
            .depth;

        let depth = parent_depth + 1;
        let clamped_val = heuristic_value.clamp(0.0, 1.0);
        let fp = next_state.fingerprint();

        if deduplicate_states && let Some(entry) = self.transpositions.get_mut(&fp) {
            entry.hit_count += 1;
            self.total_transposition_hits += 1;
            if entry.best_depth <= depth && entry.best_score >= clamped_val - 1e-6 {
                return Ok(None);
            }
        }

        let child_id = ThoughtNodeId(self.arena.len());
        let child = ThoughtNode {
            id: child_id,
            parent: Some(parent_id),
            depth,
            proposal: Some(proposal),
            state_snapshot: next_state,
            state_fingerprint: fp.clone(),
            status: ThoughtStatus::Open,
            children: Vec::new(),
            heuristic_value: clamped_val,
            uncertainty: uncertainty.clamp(0.0, 1.0),
            visit_count: 0,
            total_value: 0.0,
            max_value: clamped_val,
            virtual_loss: 0.0,
            constraints_injected: Vec::new(),
        };
        self.arena.push(child);
        if let Some(parent_mut) = self.arena.get_mut(parent_id.0) {
            parent_mut.children.push(child_id);
            if parent_mut.status == ThoughtStatus::Open {
                parent_mut.status = ThoughtStatus::Expanded;
            }
        }

        self.transpositions
            .entry(fp)
            .and_modify(|e| {
                if depth < e.best_depth || clamped_val > e.best_score {
                    e.canonical_node = child_id;
                    e.best_depth = depth.min(e.best_depth);
                    e.best_score = clamped_val.max(e.best_score);
                }
            })
            .or_insert(TranspositionEntry {
                canonical_node: child_id,
                best_depth: depth,
                best_score: clamped_val,
                hit_count: 0,
            });

        Ok(Some(child_id))
    }

    /// Reconstructs the root-to-target chain of `ThoughtNodeId`s.
    pub fn lineage_path(&self, target_id: ThoughtNodeId) -> AutonomyResult<Vec<ThoughtNodeId>> {
        if target_id.0 >= self.arena.len() {
            return Err(AutonomyError::NodeNotFound(target_id.to_string()));
        }
        let mut path = Vec::new();
        let mut cursor = Some(target_id);
        while let Some(cur) = cursor {
            path.push(cur);
            cursor = self.arena.get(cur.0).and_then(|n| n.parent);
        }
        path.reverse();
        Ok(path)
    }

    /// Extracts ordered `ReasoningActionProposal`s along the root-to-target trajectory.
    pub fn extract_action_plan(
        &self,
        target_id: ThoughtNodeId,
    ) -> AutonomyResult<Vec<ReasoningActionProposal>> {
        let path = self.lineage_path(target_id)?;
        let mut actions = Vec::new();
        for nid in path {
            if let Some(prop) = self.arena.get(nid.0).and_then(|n| n.proposal.clone()) {
                actions.push(prop);
            }
        }
        Ok(actions)
    }

    /// Recursively marks a subtree `Pruned` so neither Beam Search nor MCTS expands its descendants.
    pub fn prune_subtree(&mut self, subtree_root: ThoughtNodeId) -> usize {
        let mut stack = vec![subtree_root];
        let mut count = 0usize;
        while let Some(cur) = stack.pop() {
            if let Some(node) = self.arena.get_mut(cur.0) {
                if node.status != ThoughtStatus::Pruned {
                    node.status = ThoughtStatus::Pruned;
                    count += 1;
                }
                let children = node.children.clone();
                stack.extend(children);
            }
        }
        count
    }

    /// Computes overall statistics across all arena nodes.
    pub fn stats(&self) -> ThoughtTreeStats {
        let mut max_depth_reached = 0usize;
        let mut open_leaves = 0usize;
        let mut pruned_nodes = 0usize;
        let mut goal_nodes = 0usize;
        let mut expanded_parents = 0usize;
        let mut total_children = 0usize;

        for node in &self.arena {
            max_depth_reached = max_depth_reached.max(node.depth);
            match node.status {
                ThoughtStatus::Open => open_leaves += 1,
                ThoughtStatus::Pruned => pruned_nodes += 1,
                ThoughtStatus::GoalReached => goal_nodes += 1,
                _ => {}
            }
            if !node.children.is_empty() {
                expanded_parents += 1;
                total_children += node.children.len();
            }
        }

        let avg_branching_factor = if expanded_parents == 0 {
            0.0
        } else {
            total_children as f64 / expanded_parents as f64
        };

        ThoughtTreeStats {
            total_nodes: self.arena.len(),
            max_depth_reached,
            open_leaves,
            pruned_nodes,
            goal_nodes,
            transposition_hits: self.total_transposition_hits,
            avg_branching_factor,
        }
    }
}
