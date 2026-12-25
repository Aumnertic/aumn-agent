//! Hierarchical Token, Cost, Wall-Time & Tool-Call Quota Tree (`QuotaTree`) — Parent-to-Subagent
//! Budget Delegation, Pre-Flight `QuotaLease` Reservation & Refund Reconciliation, Cascading
//! Subtree Revocation, and Sibling Slack Rebalancing.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::a2a_swarm::error::{A2aError, A2aResult};

/// Multi-dimensional resource consumption or budget ceiling vector.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceBudget {
    /// Total LLM tokens (`prompt + completion`).
    pub tokens: u64,
    /// Monetary spend in micro-USD (`1e-6` USD).
    pub cost_micros_usd: u64,
    /// Cumulative execution wall-clock time in milliseconds.
    pub wall_time_ms: u64,
    /// Number of external tool or A2A RPC calls.
    pub tool_calls: u64,
}

impl ResourceBudget {
    /// Creates a new [`ResourceBudget`].
    pub const fn new(
        tokens: u64,
        cost_micros_usd: u64,
        wall_time_ms: u64,
        tool_calls: u64,
    ) -> Self {
        Self {
            tokens,
            cost_micros_usd,
            wall_time_ms,
            tool_calls,
        }
    }

    /// Returns `true` if every dimension of `self` is `<= ceiling`.
    pub const fn fits_within(self, ceiling: Self) -> bool {
        self.tokens <= ceiling.tokens
            && self.cost_micros_usd <= ceiling.cost_micros_usd
            && self.wall_time_ms <= ceiling.wall_time_ms
            && self.tool_calls <= ceiling.tool_calls
    }

    /// Component-wise saturating addition.
    pub const fn saturating_add(self, rhs: Self) -> Self {
        Self {
            tokens: self.tokens.saturating_add(rhs.tokens),
            cost_micros_usd: self.cost_micros_usd.saturating_add(rhs.cost_micros_usd),
            wall_time_ms: self.wall_time_ms.saturating_add(rhs.wall_time_ms),
            tool_calls: self.tool_calls.saturating_add(rhs.tool_calls),
        }
    }

    /// Component-wise saturating subtraction.
    pub const fn saturating_sub(self, rhs: Self) -> Self {
        Self {
            tokens: self.tokens.saturating_sub(rhs.tokens),
            cost_micros_usd: self.cost_micros_usd.saturating_sub(rhs.cost_micros_usd),
            wall_time_ms: self.wall_time_ms.saturating_sub(rhs.wall_time_ms),
            tool_calls: self.tool_calls.saturating_sub(rhs.tool_calls),
        }
    }

    /// Component-wise minimum.
    pub fn min_with(self, rhs: Self) -> Self {
        Self {
            tokens: self.tokens.min(rhs.tokens),
            cost_micros_usd: self.cost_micros_usd.min(rhs.cost_micros_usd),
            wall_time_ms: self.wall_time_ms.min(rhs.wall_time_ms),
            tool_calls: self.tool_calls.min(rhs.tool_calls),
        }
    }

    /// Maximum utilization ratio `[0.0, +inf)` across all four dimensions relative to `ceiling`.
    pub fn max_utilization_ratio(self, ceiling: Self) -> f64 {
        let ratio = |used: u64, cap: u64| -> f64 {
            if cap == 0 {
                if used == 0 { 0.0 } else { f64::INFINITY }
            } else {
                used as f64 / cap as f64
            }
        };
        ratio(self.tokens, ceiling.tokens)
            .max(ratio(self.cost_micros_usd, ceiling.cost_micros_usd))
            .max(ratio(self.wall_time_ms, ceiling.wall_time_ms))
            .max(ratio(self.tool_calls, ceiling.tool_calls))
    }

    /// Identifies the first resource dimension where `self > ceiling`.
    pub fn first_exceeded_dimension(self, ceiling: Self) -> Option<&'static str> {
        if self.tokens > ceiling.tokens {
            Some("tokens")
        } else if self.cost_micros_usd > ceiling.cost_micros_usd {
            Some("cost_micros_usd")
        } else if self.wall_time_ms > ceiling.wall_time_ms {
            Some("wall_time_ms")
        } else if self.tool_calls > ceiling.tool_calls {
            Some("tool_calls")
        } else {
            None
        }
    }
}

/// Administrative state of a node in the [`QuotaTree`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum QuotaNodeStatus {
    /// Node can acquire leases and spawn subagent budgets within its remaining ceiling.
    Active,
    /// Temporarily frozen; existing work finishes, new leases rejected.
    Frozen {
        /// Reason for freeze.
        reason: String,
    },
    /// Permanently revoked (cascades to all descendant subagents).
    Revoked {
        /// Reason for revocation.
        reason: String,
    },
}

/// Accounting snapshot of a single agent/subagent scope inside [`QuotaTree`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaNode {
    /// Unique scope / agent identifier.
    pub node_id: String,
    /// Parent scope identifier (`None` for the root swarm budget).
    pub parent_id: Option<String>,
    /// Child subagent scope identifiers.
    pub children: Vec<String>,
    /// Total ceiling granted to this node (inclusive of its own spend and delegated children).
    pub ceiling: ResourceBudget,
    /// Finalized resources irreversibly consumed directly by this node.
    pub direct_spent: ResourceBudget,
    /// In-flight pre-flight reservations held directly on this node.
    pub direct_reserved: ResourceBudget,
    /// Sum of `ceiling` values currently carved out and delegated to child subagents.
    pub delegated_to_children: ResourceBudget,
    /// Administrative lifecycle status.
    pub status: QuotaNodeStatus,
}

impl QuotaNode {
    /// Total committed footprint (`direct_spent + direct_reserved + delegated_to_children`).
    pub fn total_committed(&self) -> ResourceBudget {
        self.direct_spent
            .saturating_add(self.direct_reserved)
            .saturating_add(self.delegated_to_children)
    }

    /// Unallocated headroom available for new direct leases or new child subagent allocations.
    pub fn available_headroom(&self) -> ResourceBudget {
        self.ceiling.saturating_sub(self.total_committed())
    }
}

/// Pre-flight resource reservation token acquired before running an LLM turn or tool invocation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuotaLease {
    /// Unique lease identifier.
    pub lease_id: String,
    /// Owning quota node ID.
    pub node_id: String,
    /// Reserved resource amounts.
    pub reserved: ResourceBudget,
}

/// Hierarchical quota enforcement tree preventing runaway subagent token, cost, or time amplification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QuotaTree {
    root_id: String,
    nodes: BTreeMap<String, QuotaNode>,
    active_leases: BTreeMap<String, QuotaLease>,
    soft_warning_ratio: f64,
}

impl QuotaTree {
    /// Creates a new [`QuotaTree`] rooted at `root_id` with total swarm `root_ceiling`.
    pub fn new(root_id: impl Into<String>, root_ceiling: ResourceBudget) -> Self {
        let rid = root_id.into();
        let root = QuotaNode {
            node_id: rid.clone(),
            parent_id: None,
            children: Vec::new(),
            ceiling: root_ceiling,
            direct_spent: ResourceBudget::default(),
            direct_reserved: ResourceBudget::default(),
            delegated_to_children: ResourceBudget::default(),
            status: QuotaNodeStatus::Active,
        };
        let mut nodes = BTreeMap::new();
        nodes.insert(rid.clone(), root);
        Self {
            root_id: rid,
            nodes,
            active_leases: BTreeMap::new(),
            soft_warning_ratio: 0.85,
        }
    }

    /// Configures the utilization ratio (e.g., `0.85`) above which `is_near_exhaustion` triggers.
    pub fn with_soft_warning_ratio(mut self, ratio: f64) -> Self {
        self.soft_warning_ratio = ratio.clamp(0.1, 1.0);
        self
    }

    /// Root node ID.
    pub fn root_id(&self) -> &str {
        &self.root_id
    }

    /// Looks up a [`QuotaNode`] by ID.
    pub fn get_node(&self, node_id: &str) -> Option<&QuotaNode> {
        self.nodes.get(node_id)
    }

    /// Carves `child_ceiling` out of `parent_id`'s unallocated headroom and registers `child_id`.
    ///
    /// Guarantees strict conservation of budget: the sum of all children's ceilings plus the
    /// parent's direct spend/reservations never exceeds `parent.ceiling`.
    pub fn allocate_child(
        &mut self,
        parent_id: &str,
        child_id: impl Into<String>,
        child_ceiling: ResourceBudget,
    ) -> A2aResult<()> {
        let cid = child_id.into();
        if cid.trim().is_empty() || self.nodes.contains_key(&cid) {
            return Err(A2aError::Governance(format!(
                "invalid or duplicate quota node ID `{cid}`"
            )));
        }
        self.ensure_node_active(parent_id)?;

        let parent = self.nodes.get_mut(parent_id).ok_or_else(|| {
            A2aError::Governance(format!("parent quota node `{parent_id}` not found"))
        })?;
        let headroom = parent.available_headroom();
        if let Some(dim) = child_ceiling.first_exceeded_dimension(headroom) {
            return Err(A2aError::Governance(format!(
                "cannot delegate `{cid}` under `{parent_id}`: requested `{dim}` exceeds parent available headroom"
            )));
        }

        parent.delegated_to_children = parent.delegated_to_children.saturating_add(child_ceiling);
        parent.children.push(cid.clone());

        self.nodes.insert(
            cid.clone(),
            QuotaNode {
                node_id: cid,
                parent_id: Some(parent_id.to_owned()),
                children: Vec::new(),
                ceiling: child_ceiling,
                direct_spent: ResourceBudget::default(),
                direct_reserved: ResourceBudget::default(),
                delegated_to_children: ResourceBudget::default(),
                status: QuotaNodeStatus::Active,
            },
        );
        Ok(())
    }

    /// Reserves `requested` resources on `node_id` prior to executing an agent step.
    pub fn acquire_lease(
        &mut self,
        node_id: &str,
        requested: ResourceBudget,
    ) -> A2aResult<QuotaLease> {
        self.ensure_node_active(node_id)?;
        let node = self
            .nodes
            .get_mut(node_id)
            .ok_or_else(|| A2aError::Governance(format!("quota node `{node_id}` not found")))?;

        let headroom = node.available_headroom();
        if let Some(dim) = requested.first_exceeded_dimension(headroom) {
            return Err(A2aError::Governance(format!(
                "quota exhausted on `{node_id}` for dimension `{dim}`"
            )));
        }

        node.direct_reserved = node.direct_reserved.saturating_add(requested);
        let lease = QuotaLease {
            lease_id: Uuid::new_v4().to_string(),
            node_id: node_id.to_owned(),
            reserved: requested,
        };
        self.active_leases.insert(lease.lease_id.clone(), lease.clone());
        Ok(lease)
    }

    /// Settles an active [`QuotaLease`] with `actual_used`: releases the reservation, records
    /// `actual_used` against `direct_spent`, and if an unexpected overage pushed `total_committed`
    /// past `node.ceiling`, automatically freezes `node_id` and returns a governance error.
    pub fn commit_lease(
        &mut self,
        lease_id: &str,
        actual_used: ResourceBudget,
    ) -> A2aResult<ResourceBudget> {
        let lease = self.active_leases.remove(lease_id).ok_or_else(|| {
            A2aError::Governance(format!("unknown or already settled quota lease `{lease_id}`"))
        })?;
        let node = self.nodes.get_mut(&lease.node_id).ok_or_else(|| {
            A2aError::Governance(format!("quota node `{}` missing", lease.node_id))
        })?;

        node.direct_reserved = node.direct_reserved.saturating_sub(lease.reserved);
        node.direct_spent = node.direct_spent.saturating_add(actual_used);

        let committed = node.total_committed();
        if let Some(dim) = committed.first_exceeded_dimension(node.ceiling) {
            node.status = QuotaNodeStatus::Frozen {
                reason: format!("post-commit overage on `{dim}`"),
            };
            return Err(A2aError::Governance(format!(
                "quota overage on `{}` after settling lease `{lease_id}` (dimension `{dim}`); node frozen",
                lease.node_id
            )));
        }

        Ok(node.available_headroom())
    }

    /// Releases an unused [`QuotaLease`] in full without charging `direct_spent`.
    pub fn release_lease(&mut self, lease_id: &str) -> A2aResult<()> {
        let lease = self.active_leases.remove(lease_id).ok_or_else(|| {
            A2aError::Governance(format!("unknown quota lease `{lease_id}`"))
        })?;
        if let Some(node) = self.nodes.get_mut(&lease.node_id) {
            node.direct_reserved = node.direct_reserved.saturating_sub(lease.reserved);
        }
        Ok(())
    }

    /// Reclaims `reclaim_fraction` (`0.0..=1.0`) of idle unallocated headroom from all active
    /// children of `parent_id` back into `parent_id`, then redistributes it evenly among children
    /// whose utilization exceeds `soft_warning_ratio`. Returns the total tokens redistributed.
    pub fn rebalance_siblings(
        &mut self,
        parent_id: &str,
        reclaim_fraction: f64,
    ) -> A2aResult<ResourceBudget> {
        let frac = reclaim_fraction.clamp(0.0, 0.9);
        let child_ids = self
            .nodes
            .get(parent_id)
            .ok_or_else(|| A2aError::Governance(format!("parent `{parent_id}` not found")))?
            .children
            .clone();

        if child_ids.len() < 2 {
            return Ok(ResourceBudget::default());
        }

        let mut pooled = ResourceBudget::default();
        let mut pressured_children = Vec::new();

        for cid in &child_ids {
            let Some(child) = self.nodes.get_mut(cid) else {
                continue;
            };
            if child.status != QuotaNodeStatus::Active {
                continue;
            }
            let util = child.total_committed().max_utilization_ratio(child.ceiling);
            if util >= self.soft_warning_ratio {
                pressured_children.push(cid.clone());
            } else {
                let slack = child.available_headroom();
                let reclaimed = scale_budget(slack, frac);
                child.ceiling = child.ceiling.saturating_sub(reclaimed);
                pooled = pooled.saturating_add(reclaimed);
            }
        }

        if pooled == ResourceBudget::default() {
            return Ok(ResourceBudget::default());
        }

        if pressured_children.is_empty() {
            // Return reclaimed slack to the parent's unallocated reserve.
            if let Some(parent) = self.nodes.get_mut(parent_id) {
                parent.delegated_to_children =
                    parent.delegated_to_children.saturating_sub(pooled);
            }
            return Ok(pooled);
        }

        let k = pressured_children.len() as u64;
        let share = ResourceBudget {
            tokens: pooled.tokens / k,
            cost_micros_usd: pooled.cost_micros_usd / k,
            wall_time_ms: pooled.wall_time_ms / k,
            tool_calls: pooled.tool_calls / k,
        };
        let mut distributed = ResourceBudget::default();
        for cid in &pressured_children {
            if let Some(child) = self.nodes.get_mut(cid) {
                child.ceiling = child.ceiling.saturating_add(share);
                distributed = distributed.saturating_add(share);
            }
        }
        let leftover = pooled.saturating_sub(distributed);
        if let Some(parent) = self.nodes.get_mut(parent_id) {
            parent.delegated_to_children = parent.delegated_to_children.saturating_sub(leftover);
        }
        Ok(distributed)
    }

    /// Recursively revokes `target_id` and its entire descendant subtree, canceling all active
    /// leases held within the subtree and returning unspent headroom to `target_id`'s parent.
    pub fn revoke_subtree(&mut self, target_id: &str, reason: impl Into<String>) -> A2aResult<usize> {
        if !self.nodes.contains_key(target_id) {
            return Err(A2aError::Governance(format!(
                "quota node `{target_id}` not found"
            )));
        }
        let reason_str = reason.into();
        let mut stack = vec![target_id.to_owned()];
        let mut visited_ids = Vec::new();

        while let Some(curr) = stack.pop() {
            if let Some(node) = self.nodes.get(&curr) {
                for child in &node.children {
                    stack.push(child.clone());
                }
            }
            visited_ids.push(curr);
        }

        // Cancel active leases held by any node in the revoked subtree.
        let lease_ids_to_drop: Vec<String> = self
            .active_leases
            .iter()
            .filter(|(_, l)| visited_ids.contains(&l.node_id))
            .map(|(lid, _)| lid.clone())
            .collect();
        for lid in lease_ids_to_drop {
            let _ = self.release_lease(&lid);
        }

        for nid in &visited_ids {
            if let Some(node) = self.nodes.get_mut(nid) {
                node.status = QuotaNodeStatus::Revoked {
                    reason: reason_str.clone(),
                };
            }
        }

        // Return unspent slack of `target_id` back to its immediate parent.
        let parent_and_refund = self.nodes.get_mut(target_id).and_then(|target| {
            let refund = target.available_headroom();
            target.ceiling = target.ceiling.saturating_sub(refund);
            target.parent_id.clone().map(|pid| (pid, refund))
        });
        if let Some((pid, refund)) = parent_and_refund
            && let Some(parent) = self.nodes.get_mut(&pid)
        {
            parent.delegated_to_children = parent.delegated_to_children.saturating_sub(refund);
        }

        Ok(visited_ids.len())
    }

    /// Computes rolled-up actual spend across the entire tree (sum of `direct_spent` on all nodes).
    pub fn total_swarm_spent(&self) -> ResourceBudget {
        self.nodes
            .values()
            .fold(ResourceBudget::default(), |acc, n| {
                acc.saturating_add(n.direct_spent)
            })
    }

    /// Returns `true` if `node_id` (or any of its ancestors) exceeds `soft_warning_ratio`.
    pub fn is_near_exhaustion(&self, node_id: &str) -> bool {
        let mut cursor = Some(node_id);
        while let Some(id) = cursor {
            let Some(node) = self.nodes.get(id) else {
                break;
            };
            if node.total_committed().max_utilization_ratio(node.ceiling)
                >= self.soft_warning_ratio
            {
                return true;
            }
            cursor = node.parent_id.as_deref();
        }
        false
    }

    fn ensure_node_active(&self, node_id: &str) -> A2aResult<()> {
        let mut cursor = Some(node_id);
        while let Some(id) = cursor {
            let node = self.nodes.get(id).ok_or_else(|| {
                A2aError::Governance(format!("quota node `{id}` does not exist"))
            })?;
            match &node.status {
                QuotaNodeStatus::Active => {}
                QuotaNodeStatus::Frozen { reason } => {
                    return Err(A2aError::Governance(format!(
                        "quota node `{id}` is frozen: {reason}"
                    )));
                }
                QuotaNodeStatus::Revoked { reason } => {
                    return Err(A2aError::Governance(format!(
                        "quota ancestor `{id}` is revoked: {reason}"
                    )));
                }
            }
            cursor = node.parent_id.as_deref();
        }
        Ok(())
    }
}

fn scale_budget(b: ResourceBudget, factor: f64) -> ResourceBudget {
    ResourceBudget {
        tokens: (b.tokens as f64 * factor).floor() as u64,
        cost_micros_usd: (b.cost_micros_usd as f64 * factor).floor() as u64,
        wall_time_ms: (b.wall_time_ms as f64 * factor).floor() as u64,
        tool_calls: (b.tool_calls as f64 * factor).floor() as u64,
    }
}
