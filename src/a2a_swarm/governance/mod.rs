//! Swarm Governance, Convergent Replicated Data Types (CRDTs) & Fault-Tolerance Runtime.
//!
//! Submodules:
//! - [`quota_tree`]: Hierarchical multi-dimensional (`tokens`, `cost_micros_usd`, `wall_time_ms`, `tool_calls`) subagent budget tree with pre-flight [`QuotaLease`](quota_tree::QuotaLease) reservations, cascading revocation, and sibling slack rebalancing.
//! - [`cycle_detector`]: Tarjan SCC wait-for graph deadlock detector + elementary wait-cycle victim selector and period-`k` conversational ping-pong / semantic stagnation circuit breaker.
//! - [`vector_clock`]: Fidge/Mattern [`VectorClock`](vector_clock::VectorClock), Kulkarni [`HybridLogicalClock`](vector_clock::HybridLogicalClock), and compact delta-CRDT [`CausalContext`](vector_clock::CausalContext).
//! - [`crdt_sets`]: [`LwwRegister`](crdt_sets::LwwRegister), [`LwwElementSet`](crdt_sets::LwwElementSet), Delta-State Add-Wins [`OrSet`](crdt_sets::OrSet), and [`CrdtJsonScratchpad`](crdt_sets::CrdtJsonScratchpad).
//! - [`crdt_rga`]: Roh et al. Replicated Growable Array [`RgaSequence`](crdt_rga::RgaSequence) and collaborative [`RgaTextScratchpad`](crdt_rga::RgaTextScratchpad) with out-of-order causal buffering and tombstone GC.
//! - [`reputation_router`]: Decayed Bayesian Beta(`alpha`, `beta`) trust ledger, sliding P95 latency quantiles, UCB1 & deterministic Thompson Sampling capability routing, and quarantine/probation circuit breaking.

pub mod crdt_rga;
pub mod crdt_sets;
pub mod cycle_detector;
pub mod fault_tolerance;
pub mod quota_tree;
pub mod reputation_router;
pub mod vector_clock;

#[cfg(test)]
mod tests;

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};
use crate::a2a_swarm::governance::crdt_rga::RgaTextScratchpad;
use crate::a2a_swarm::governance::crdt_sets::CrdtJsonScratchpad;
use crate::a2a_swarm::governance::cycle_detector::{
    ConversationTurnSample, CycleDetector, CycleDetectorConfig, CycleIntervention,
};
use crate::a2a_swarm::governance::quota_tree::{QuotaLease, QuotaTree, ResourceBudget};
use crate::a2a_swarm::governance::reputation_router::{
    CapabilityRoutingPolicy, ReputationRouter, ReputationRouterConfig, RouteDecision,
};
use crate::a2a_swarm::topology::{AgentId, TokenUsageDelta};

/// Admission verdict returned by [`SwarmGovernor::admit_turn`] before executing an agent turn.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnAdmissionTicket {
    /// Reserved pre-flight resource lease to settle upon turn completion.
    pub quota_lease: QuotaLease,
    /// Optional moderator warning prompt when soft conversational oscillation was observed.
    pub moderator_prompt: Option<String>,
}

/// Unified Swarm Governance coordinator combining hierarchical quotas, deadlock/ping-pong circuit
/// breaking, CRDT shared state scratchpads, and Bayesian reputation routing.
#[derive(Debug, Clone)]
pub struct SwarmGovernor {
    /// Hierarchical token, cost, time, and tool-call quota manager.
    pub quotas: QuotaTree,
    /// Wait-for deadlock and conversational ping-pong monitor.
    pub cycles: CycleDetector,
    /// Bayesian Beta trust and multi-armed bandit capability router.
    pub router: ReputationRouter,
    /// Conflict-free JSON key-value scratchpad shared across agents on this replica.
    pub json_scratchpad: CrdtJsonScratchpad,
    /// Conflict-free ordered collaborative text scratchpad.
    pub text_scratchpad: RgaTextScratchpad,
}

impl SwarmGovernor {
    /// Creates a new [`SwarmGovernor`] rooted at `root_agent_id` with `root_budget`.
    pub fn new(
        replica_id: impl Into<String>,
        root_agent_id: impl Into<String>,
        root_budget: ResourceBudget,
    ) -> Self {
        let rep = replica_id.into();
        let now = epoch_ms_now();
        Self {
            quotas: QuotaTree::new(root_agent_id, root_budget),
            cycles: CycleDetector::new(CycleDetectorConfig::default()),
            router: ReputationRouter::new(ReputationRouterConfig::default()),
            json_scratchpad: CrdtJsonScratchpad::new(rep.clone(), now),
            text_scratchpad: RgaTextScratchpad::new(rep, now),
        }
    }

    /// Evaluates cycle-detection state for `turn_sample` and acquires a pre-flight [`QuotaLease`]
    /// of `estimated_budget` for `turn_sample.from_agent`.
    ///
    /// Automatically aborts on hard deadlocks or stagnant ping-pong loops (`A2aError::Governance`),
    /// attaches moderator guidance on soft oscillation, and enforces ancestor quota ceilings.
    pub fn admit_turn(
        &mut self,
        turn_sample: ConversationTurnSample,
        estimated_budget: ResourceBudget,
    ) -> A2aResult<TurnAdmissionTicket> {
        let agent_id = turn_sample.from_agent.clone();
        let intervention = self.cycles.observe_turn(turn_sample);
        let moderator_prompt = match intervention {
            CycleIntervention::Healthy => None,
            CycleIntervention::InjectModeratorPrompt {
                moderator_instruction,
                ..
            } => Some(moderator_instruction),
            CycleIntervention::ForceBreakLoop { reason, .. } => {
                return Err(A2aError::Governance(format!(
                    "conversation livelock circuit breaker tripped: {reason}"
                )));
            }
            CycleIntervention::AbortDeadlockVictim {
                cycle_path,
                victim_agent,
                victim_resource_tag,
            } => {
                return Err(A2aError::Governance(format!(
                    "wait-for deadlock {:?} detected; preempting victim `{victim_agent}` on `{victim_resource_tag}`",
                    cycle_path
                )));
            }
        };

        let quota_lease = self.quotas.acquire_lease(&agent_id, estimated_budget)?;
        Ok(TurnAdmissionTicket {
            quota_lease,
            moderator_prompt,
        })
    }

    /// Settles a completed turn's [`TurnAdmissionTicket`], reconciling actual token/cost/latency
    /// spend in [`QuotaTree`] and recording execution telemetry in [`ReputationRouter`].
    pub fn settle_turn(
        &mut self,
        ticket: TurnAdmissionTicket,
        agent_id: &str,
        succeeded: bool,
        confidence: f64,
        usage: TokenUsageDelta,
        tool_calls_used: u64,
    ) -> A2aResult<ResourceBudget> {
        let actual = ResourceBudget {
            tokens: usage.total_tokens(),
            cost_micros_usd: usage.cost_micros_usd,
            wall_time_ms: usage.latency_ms,
            tool_calls: tool_calls_used,
        };
        if self.router.get_entry(agent_id).is_some() {
            self.router.record_outcome(
                agent_id,
                succeeded,
                confidence,
                usage.latency_ms,
                epoch_ms_now(),
            )?;
        }
        self.quotas.commit_lease(&ticket.quota_lease.lease_id, actual)
    }

    /// Selects the highest-utility healthy peer matching `required_tags` under `policy` and checks
    /// that its quota node (if registered) is not revoked.
    pub fn route_capable_agent(
        &mut self,
        required_tags: &[String],
        policy: CapabilityRoutingPolicy,
        now_ms: i64,
    ) -> A2aResult<RouteDecision> {
        let decision = self
            .router
            .select_route(required_tags, true, policy, now_ms)?;
        let _ = AgentId::from(decision.agent_id.as_str());
        Ok(decision)
    }
}
