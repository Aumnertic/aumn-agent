use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::{ConditionExpr, TaskContract};
use crate::autonomy_loop::htn::domain::{PrimitiveOperator, TaskSignature};
use crate::autonomy_loop::htn::scheduler::ResourceKind;
use crate::autonomy_loop::htn::world_state::{FluentKey, VariableBindings, WorldState};
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Lifecycle state of an executable primitive node inside the `DynamicTaskDag`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DagNodeStatus {
    Pending,
    Ready,
    Running,
    Succeeded,
    Failed,
    Blocked,
    Skipped,
    Cancelled,
}

impl DagNodeStatus {
    pub fn is_terminal(self) -> bool {
        matches!(
            self,
            Self::Succeeded | Self::Skipped | Self::Cancelled
        )
    }

    pub fn satisfies_downstream_dependency(self) -> bool {
        matches!(self, Self::Succeeded | Self::Skipped)
    }
}

impl fmt::Display for DagNodeStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::Pending => "pending",
            Self::Ready => "ready",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Blocked => "blocked",
            Self::Skipped => "skipped",
            Self::Cancelled => "cancelled",
        };
        f.write_str(label)
    }
}

/// Atomic task vertex inside `DynamicTaskDag`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DagNode {
    pub node_id: String,
    pub parent_compound_id: Option<String>,
    pub signature: TaskSignature,
    pub operator_name: String,
    pub tool_binding: String,
    pub description: String,
    pub bindings: VariableBindings,
    pub status: DagNodeStatus,
    pub estimated_duration_ms: u64,
    pub actual_duration_ms: Option<u64>,
    pub cost_units: u32,
    pub idempotent: bool,
    pub optional: bool,
    pub retry_count: u32,
    pub max_retries: u32,
    pub resource_demands: BTreeMap<ResourceKind, u64>,
    pub contract: TaskContract,
    pub last_error: Option<String>,
}

impl DagNode {
    pub fn from_primitive(
        node_id: String,
        parent_compound_id: Option<String>,
        signature: TaskSignature,
        bindings: VariableBindings,
        op: &PrimitiveOperator,
        optional: bool,
    ) -> Self {
        Self {
            node_id,
            parent_compound_id,
            signature,
            operator_name: op.name.clone(),
            tool_binding: op.tool_binding.clone(),
            description: op.description.clone(),
            bindings,
            status: DagNodeStatus::Pending,
            estimated_duration_ms: op.estimated_duration_ms,
            actual_duration_ms: None,
            cost_units: op.cost_units,
            idempotent: op.idempotent,
            optional,
            retry_count: 0,
            max_retries: op.max_retries,
            resource_demands: op.resource_demands.clone(),
            contract: op.contract.clone(),
            last_error: None,
        }
    }

    pub fn effective_duration_ms(&self) -> u64 {
        self.actual_duration_ms
            .unwrap_or(self.estimated_duration_ms)
            .max(1)
    }
}

/// Protected causal interval `producer_id --[fluent_key]--> consumer_id` in partial-order planning.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CausalLink {
    pub producer_id: String,
    pub consumer_id: String,
    pub fluent_key: FluentKey,
    pub condition_label: String,
    pub protected_expr: ConditionExpr,
}

/// Detected clobber threat where `clobberer_id` could execute concurrently between `producer_id`
/// and `consumer_id` while mutating `fluent_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CausalThreat {
    pub producer_id: String,
    pub consumer_id: String,
    pub clobberer_id: String,
    pub fluent_key: FluentKey,
}

/// Ordering constraint added to eliminate a `CausalThreat`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThreatResolution {
    /// Force `clobberer_id` to run strictly after `consumer_id` (`consumer -> clobberer`).
    Promotion {
        consumer_id: String,
        clobberer_id: String,
    },
    /// Force `clobberer_id` to run strictly before `producer_id` (`clobberer -> producer`).
    Demotion {
        clobberer_id: String,
        producer_id: String,
    },
}

/// Dynamic Partial-Order Execution DAG supporting cycle validation, causal threat resolution,
/// frontier scheduling, and runtime subgraph splicing during dynamic replanning.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DynamicTaskDag {
    nodes: BTreeMap<String, DagNode>,
    /// `dependents[u]` contains every `v` such that `u -> v` (`u` must precede `v`).
    dependents: BTreeMap<String, BTreeSet<String>>,
    /// `dependencies[v]` contains every `u` such that `u -> v`.
    dependencies: BTreeMap<String, BTreeSet<String>>,
    causal_links: Vec<CausalLink>,
}

impl DynamicTaskDag {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }

    pub fn nodes(&self) -> &BTreeMap<String, DagNode> {
        &self.nodes
    }

    pub fn get_node(&self, node_id: &str) -> Option<&DagNode> {
        self.nodes.get(node_id)
    }

    pub fn get_node_mut(&mut self, node_id: &str) -> Option<&mut DagNode> {
        self.nodes.get_mut(node_id)
    }

    pub fn causal_links(&self) -> &[CausalLink] {
        &self.causal_links
    }

    pub fn predecessors_of(&self, node_id: &str) -> BTreeSet<String> {
        self.dependencies
            .get(node_id)
            .cloned()
            .unwrap_or_default()
    }

    pub fn successors_of(&self, node_id: &str) -> BTreeSet<String> {
        self.dependents.get(node_id).cloned().unwrap_or_default()
    }

    pub fn add_node(&mut self, node: DagNode) -> AutonomyResult<()> {
        let id = node.node_id.clone();
        if self.nodes.contains_key(&id) {
            return Err(AutonomyError::InvalidDomain(format!(
                "duplicate DAG node `{id}`"
            )));
        }
        self.dependents.entry(id.clone()).or_default();
        self.dependencies.entry(id.clone()).or_default();
        self.nodes.insert(id, node);
        Ok(())
    }

    /// Adds precedence edge `before_id -> after_id`, rejecting edges that would introduce a cycle.
    pub fn add_dependency(&mut self, before_id: &str, after_id: &str) -> AutonomyResult<()> {
        if !self.nodes.contains_key(before_id) {
            return Err(AutonomyError::NodeNotFound(before_id.to_string()));
        }
        if !self.nodes.contains_key(after_id) {
            return Err(AutonomyError::NodeNotFound(after_id.to_string()));
        }
        if before_id == after_id || self.can_reach(after_id, before_id) {
            return Err(AutonomyError::DagCycleDetected {
                node: after_id.to_string(),
            });
        }
        self.dependents
            .entry(before_id.to_string())
            .or_default()
            .insert(after_id.to_string());
        self.dependencies
            .entry(after_id.to_string())
            .or_default()
            .insert(before_id.to_string());
        Ok(())
    }

    pub fn remove_dependency(&mut self, before_id: &str, after_id: &str) {
        if let Some(succs) = self.dependents.get_mut(before_id) {
            succs.remove(after_id);
        }
        if let Some(preds) = self.dependencies.get_mut(after_id) {
            preds.remove(before_id);
        }
    }

    pub fn add_causal_link(&mut self, link: CausalLink) {
        if !self.causal_links.contains(&link) {
            self.causal_links.push(link);
        }
    }

    /// Returns true if there is a directed path from `source_id` to `target_id`.
    pub fn can_reach(&self, source_id: &str, target_id: &str) -> bool {
        if source_id == target_id {
            return true;
        }
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        queue.push_back(source_id);
        visited.insert(source_id);

        while let Some(cur) = queue.pop_front() {
            if let Some(neighbors) = self.dependents.get(cur) {
                for nxt in neighbors {
                    if nxt == target_id {
                        return true;
                    }
                    if visited.insert(nxt.as_str()) {
                        queue.push_back(nxt.as_str());
                    }
                }
            }
        }
        false
    }

    /// Computes a deterministic Kahn topological ordering of all nodes in the DAG.
    pub fn topological_order(&self) -> AutonomyResult<Vec<String>> {
        let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
        for id in self.nodes.keys() {
            let deg = self.dependencies.get(id).map_or(0, BTreeSet::len);
            indegree.insert(id.as_str(), deg);
        }

        let mut ready: BTreeSet<&str> = indegree
            .iter()
            .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
            .collect();
        let mut order = Vec::with_capacity(self.nodes.len());

        while let Some(u) = ready.pop_first() {
            order.push(u.to_string());
            if let Some(succs) = self.dependents.get(u) {
                for v in succs {
                    if let Some(deg) = indegree.get_mut(v.as_str()) {
                        *deg -= 1;
                        if *deg == 0 {
                            ready.insert(v.as_str());
                        }
                    }
                }
            }
        }

        if order.len() != self.nodes.len() {
            let cycle_node = indegree
                .into_iter()
                .find(|(_, deg)| *deg > 0)
                .map(|(id, _)| id.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            return Err(AutonomyError::DagCycleDetected { node: cycle_node });
        }
        Ok(order)
    }

    /// Scans all `CausalLink`s for unordered nodes whose effects mutate the protected `FluentKey`.
    pub fn detect_causal_threats(&self) -> AutonomyResult<Vec<CausalThreat>> {
        let mut threats = Vec::new();
        for link in &self.causal_links {
            for (cand_id, cand_node) in &self.nodes {
                if cand_id == &link.producer_id || cand_id == &link.consumer_id {
                    continue;
                }
                if matches!(
                    cand_node.status,
                    DagNodeStatus::Cancelled | DagNodeStatus::Skipped
                ) {
                    continue;
                }
                // If cand_id is already strictly before producer or strictly after consumer, no clobber threat!
                let ordered_before_producer = self.can_reach(cand_id, &link.producer_id);
                let ordered_after_consumer = self.can_reach(&link.consumer_id, cand_id);
                if ordered_before_producer || ordered_after_consumer {
                    continue;
                }

                let mut mutates_protected = false;
                for eff in &cand_node.contract.effects {
                    if eff.target_fluent(&cand_node.bindings)? == link.fluent_key {
                        mutates_protected = true;
                        break;
                    }
                }
                if mutates_protected {
                    threats.push(CausalThreat {
                        producer_id: link.producer_id.clone(),
                        consumer_id: link.consumer_id.clone(),
                        clobberer_id: cand_id.clone(),
                        fluent_key: link.fluent_key.clone(),
                    });
                }
            }
        }
        Ok(threats)
    }

    /// Resolves all causal-link clobber threats via Promotion (`consumer -> clobberer`) or
    /// Demotion (`clobberer -> producer`) while preserving acyclicity.
    pub fn resolve_causal_threats(&mut self) -> AutonomyResult<Vec<ThreatResolution>> {
        let mut resolutions = Vec::new();
        loop {
            let threats = self.detect_causal_threats()?;
            let Some(threat) = threats.into_iter().next() else {
                break;
            };

            // Try promotion first: consumer -> clobberer (valid if clobberer cannot reach consumer).
            if !self.can_reach(&threat.clobberer_id, &threat.consumer_id) {
                self.add_dependency(&threat.consumer_id, &threat.clobberer_id)?;
                resolutions.push(ThreatResolution::Promotion {
                    consumer_id: threat.consumer_id,
                    clobberer_id: threat.clobberer_id,
                });
            } else if !self.can_reach(&threat.producer_id, &threat.clobberer_id) {
                // Fall back to demotion: clobberer -> producer.
                self.add_dependency(&threat.clobberer_id, &threat.producer_id)?;
                resolutions.push(ThreatResolution::Demotion {
                    clobberer_id: threat.clobberer_id,
                    producer_id: threat.producer_id,
                });
            } else {
                return Err(AutonomyError::UnresolvedCausalThreat {
                    producer: threat.producer_id,
                    consumer: threat.consumer_id,
                    clobberer: threat.clobberer_id,
                });
            }
        }
        Ok(resolutions)
    }

    /// Recomputes `Pending <-> Ready` statuses based on whether upstream dependencies have completed.
    pub fn refresh_ready_frontier(&mut self) -> AutonomyResult<Vec<String>> {
        let order = self.topological_order()?;
        let mut ready_ids = Vec::new();

        for node_id in order {
            let preds = self.predecessors_of(&node_id);
            let mut all_satisfied = true;
            let mut any_blocked_or_failed = false;

            for pred_id in &preds {
                if let Some(pred) = self.nodes.get(pred_id) {
                    if !pred.status.satisfies_downstream_dependency() {
                        all_satisfied = false;
                    }
                    if matches!(
                        pred.status,
                        DagNodeStatus::Failed
                            | DagNodeStatus::Blocked
                            | DagNodeStatus::Cancelled
                    ) {
                        any_blocked_or_failed = true;
                    }
                }
            }

            if let Some(node) = self.nodes.get_mut(&node_id) {
                match node.status {
                    DagNodeStatus::Pending | DagNodeStatus::Ready | DagNodeStatus::Blocked => {
                        if any_blocked_or_failed {
                            node.status = DagNodeStatus::Blocked;
                        } else if all_satisfied {
                            node.status = DagNodeStatus::Ready;
                            ready_ids.push(node_id);
                        } else {
                            node.status = DagNodeStatus::Pending;
                        }
                    }
                    _ => {}
                }
            }
        }
        Ok(ready_ids)
    }

    pub fn ready_nodes(&self) -> Vec<&DagNode> {
        self.nodes
            .values()
            .filter(|n| n.status == DagNodeStatus::Ready)
            .collect()
    }

    pub fn is_all_completed(&self) -> bool {
        self.nodes
            .values()
            .all(|n| matches!(n.status, DagNodeStatus::Succeeded | DagNodeStatus::Skipped))
    }

    /// Marks `node_id` as `Running` after checking its preconditions against `world_state`.
    pub fn mark_running(&mut self, node_id: &str, world_state: &WorldState) -> AutonomyResult<()> {
        let node = self
            .nodes
            .get(node_id)
            .ok_or_else(|| AutonomyError::NodeNotFound(node_id.to_string()))?;
        let pre = node
            .contract
            .check_preconditions(&node.node_id, world_state, &node.bindings)?;
        if !pre.passed {
            let msg = pre
                .violations
                .iter()
                .map(|v| format!("{}: {}", v.rule_label, v.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(AutonomyError::ContractFailed {
                target: node_id.to_string(),
                details: msg,
            });
        }
        if let Some(node_mut) = self.nodes.get_mut(node_id) {
            node_mut.status = DagNodeStatus::Running;
        }
        Ok(())
    }

    /// Marks `node_id` as `Succeeded`, records duration, applies declared contract effects to `world_state`,
    /// and refreshes downstream ready tasks.
    pub fn mark_succeeded(
        &mut self,
        node_id: &str,
        actual_duration_ms: u64,
        world_state: &mut WorldState,
    ) -> AutonomyResult<Vec<String>> {
        let node = self
            .nodes
            .get(node_id)
            .cloned()
            .ok_or_else(|| AutonomyError::NodeNotFound(node_id.to_string()))?;

        for eff in &node.contract.effects {
            eff.apply(world_state, &node.bindings)?;
        }

        if let Some(node_mut) = self.nodes.get_mut(node_id) {
            node_mut.status = DagNodeStatus::Succeeded;
            node_mut.actual_duration_ms = Some(actual_duration_ms.max(1));
            node_mut.last_error = None;
        }
        self.refresh_ready_frontier()
    }

    /// Marks `node_id` as `Failed` (or `Skipped` if optional and retries are exhausted) and propagates blocking.
    pub fn mark_failed(
        &mut self,
        node_id: &str,
        error_message: impl Into<String>,
    ) -> AutonomyResult<DagNodeStatus> {
        let err_str = error_message.into();
        let resulting_status = {
            let node = self
                .nodes
                .get_mut(node_id)
                .ok_or_else(|| AutonomyError::NodeNotFound(node_id.to_string()))?;
            node.retry_count += 1;
            node.last_error = Some(err_str);
            if node.optional && node.retry_count > node.max_retries {
                node.status = DagNodeStatus::Skipped;
            } else {
                node.status = DagNodeStatus::Failed;
            }
            node.status
        };
        self.refresh_ready_frontier()?;
        Ok(resulting_status)
    }

    /// Collects transitive downstream nodes reachable from `seed_ids` that have not yet succeeded.
    pub fn transitive_unfinished_dependents(&self, seed_ids: &BTreeSet<String>) -> BTreeSet<String> {
        let mut out = BTreeSet::new();
        let mut queue: VecDeque<String> = seed_ids.iter().cloned().collect();
        while let Some(cur) = queue.pop_front() {
            if let Some(node) = self.nodes.get(&cur)
                && node.status != DagNodeStatus::Succeeded
                && out.insert(cur.clone())
                && let Some(succs) = self.dependents.get(&cur)
            {
                for s in succs {
                    queue.push_back(s.clone());
                }
            }
        }
        out
    }

    /// Dynamically splices `replacement` in place of `retired_ids`:
    /// - Completed nodes in `retired_ids` are preserved untouched.
    /// - Unfinished nodes in `retired_ids` are cancelled and disconnected from unfinished downstream consumers.
    /// - External predecessors of `retired_ids` are wired to entry roots of `replacement`.
    /// - Exit sinks of `replacement` are wired to external successors of `retired_ids`.
    pub fn splice_subgraph(
        &mut self,
        retired_ids: &BTreeSet<String>,
        replacement: &DynamicTaskDag,
    ) -> AutonomyResult<Vec<String>> {
        let active_retired: BTreeSet<String> = retired_ids
            .iter()
            .filter(|id| {
                self.nodes
                    .get(*id)
                    .is_some_and(|n| n.status != DagNodeStatus::Succeeded)
            })
            .cloned()
            .collect();

        let mut external_preds = BTreeSet::new();
        let mut external_succs = BTreeSet::new();

        for rid in &active_retired {
            for pred in self.predecessors_of(rid) {
                if !active_retired.contains(&pred) {
                    external_preds.insert(pred);
                }
            }
            for succ in self.successors_of(rid) {
                if !active_retired.contains(&succ) {
                    external_succs.insert(succ);
                }
            }
        }

        // Cancel retired nodes and sever edges to external successors so they don't permanently block.
        for rid in &active_retired {
            if let Some(node) = self.nodes.get_mut(rid) {
                node.status = DagNodeStatus::Cancelled;
            }
            for succ in external_succs.clone() {
                self.remove_dependency(rid, &succ);
            }
        }
        self.causal_links.retain(|cl| {
            !active_retired.contains(&cl.producer_id) && !active_retired.contains(&cl.consumer_id)
        });

        let mut rep_entries = Vec::new();
        let mut rep_exits = Vec::new();
        for rep_id in replacement.nodes.keys() {
            if replacement.predecessors_of(rep_id).is_empty() {
                rep_entries.push(rep_id.clone());
            }
            if replacement.successors_of(rep_id).is_empty() {
                rep_exits.push(rep_id.clone());
            }
        }

        for rep_node in replacement.nodes.values() {
            self.add_node(rep_node.clone())?;
        }
        for (u, succs) in &replacement.dependents {
            for v in succs {
                self.add_dependency(u, v)?;
            }
        }
        for link in &replacement.causal_links {
            self.add_causal_link(link.clone());
        }

        for ext_p in &external_preds {
            for entry in &rep_entries {
                self.add_dependency(ext_p, entry)?;
            }
        }
        for exit in &rep_exits {
            for ext_s in &external_succs {
                self.add_dependency(exit, ext_s)?;
            }
        }

        self.resolve_causal_threats()?;
        self.refresh_ready_frontier()
    }
}
