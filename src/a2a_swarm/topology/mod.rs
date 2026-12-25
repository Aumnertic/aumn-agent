//! Multi-Agent Orchestration Topologies (AutoGen / CrewAI / OpenAI-Swarm / FIPA inspired).
//!
//! Submodules:
//! - [`handoff`]: Typed OpenAI-Swarm style `HandoffRouter`, `ContextVariables`, transcript filters, and hop guards.
//! - [`supervisor`]: Hierarchical `SupervisorOrchestrator` with DAG topological wave scheduling, skill-affinity worker matching, parallel wave execution, and critique retries.
//! - [`pipeline`]: Sequential, conditional-branch, and fan-out/fan-in Crew-style workflow pipelines with template variable interpolation.
//! - [`a2a_adapter`]: Bidirectional bridge exposing `HandoffRouter` over `A2aServer` and wrapping remote `A2aClient` endpoints as local `SwarmAgent` participants.
//! - [`group_chat`]: Multi-party `GroupChatManager` supporting Round-Robin, Priority-Weighted, Capability-Affinity, Dynamic Selector, and finite-state Transition-Matrix speaker policies.
//! - [`blackboard`]: Partitioned `BlackboardWorkspace` with optimistic CAS versioning, provenance tracking, and priority-agenda reactive `KnowledgeSource` triggers.
//! - [`contract_net`]: FIPA Contract-Net Protocol (`ContractNetCoordinator`) with Call-For-Proposals (CFP), multi-criteria utility bidding, first-price & Vickrey second-price awards, and real-time SLA breach recovery.
//! - [`mesh_bus`]: Hierarchical wildcard topic pub/sub & request-reply `SwarmMeshBus`.
//! - [`role_crew`]: CrewAI-inspired persona-driven `RoleCrew` with shared working memory and mid-task peer consultation.
//! - [`checkpoint`]: SQLite-backed `SwarmCheckpointStore` with parent-linked time-travel session forking.

pub mod a2a_adapter;
pub mod blackboard;
pub mod checkpoint;
pub mod contract_net;
pub mod group_chat;
pub mod handoff;
pub mod mesh_bus;
pub mod pipeline;
pub mod role_crew;
pub mod supervisor;

#[cfg(test)]
mod collab_tests;
#[cfg(test)]
mod core_tests;

use std::collections::BTreeMap;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::a2a_swarm::agent_card::AgentSkill;
use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};
use crate::a2a_swarm::message::{Artifact, Message};
use crate::a2a_swarm::topology::handoff::ContextVariables;

/// Canonical logical identifier of an agent participating in an orchestration topology.
pub type AgentId = String;

/// Resource accounting delta reported by a single [`SwarmAgent`] turn.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsageDelta {
    /// Prompt / input tokens consumed.
    pub prompt_tokens: u64,
    /// Completion / output tokens generated.
    pub completion_tokens: u64,
    /// Wall-clock execution latency in milliseconds.
    pub latency_ms: u64,
    /// Estimated monetary cost in micro-USD (`1e-6` USD).
    pub cost_micros_usd: u64,
}

impl TokenUsageDelta {
    /// Total tokens (`prompt_tokens + completion_tokens`).
    pub const fn total_tokens(self) -> u64 {
        self.prompt_tokens.saturating_add(self.completion_tokens)
    }

    /// Accumulates another [`TokenUsageDelta`] using saturating arithmetic.
    pub fn accumulate(&mut self, other: Self) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self
            .completion_tokens
            .saturating_add(other.completion_tokens);
        self.latency_ms = self.latency_ms.saturating_add(other.latency_ms);
        self.cost_micros_usd = self.cost_micros_usd.saturating_add(other.cost_micros_usd);
    }
}

/// Control-flow directive emitted alongside an agent's turn output.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum SwarmTurnAction {
    /// Normal conversational response or step completion.
    Respond,
    /// Transfer active control to `target_agent` with an optional rationale and context updates.
    Handoff {
        /// Destination agent ID.
        target_agent: AgentId,
        /// Optional explanation logged in the handoff trace.
        reason: Option<String>,
    },
    /// Signal that the overarching goal is satisfied and orchestration should terminate cleanly.
    Terminate {
        /// Final summary or termination reason.
        reason: String,
    },
}

/// Structured input envelope delivered to [`SwarmAgent::execute_turn`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmTurnInput {
    /// Monotonically increasing turn index within the current topology execution.
    pub turn_index: usize,
    /// Primary task instruction or latest message directed at this agent.
    pub instruction: Message,
    /// Visible conversation history (potentially filtered by handoff or sliding-window policies).
    pub visible_history: Vec<Message>,
    /// Shared typed context variables accessible across topology hops.
    pub context: ContextVariables,
    /// Optional upstream dependency outputs keyed by step or subtask ID.
    pub upstream_outputs: BTreeMap<String, String>,
}

impl SwarmTurnInput {
    /// Constructs a fresh single-turn input with empty history and context.
    pub fn simple(instruction: Message) -> Self {
        Self {
            turn_index: 0,
            instruction,
            visible_history: Vec::new(),
            context: ContextVariables::new(),
            upstream_outputs: BTreeMap::new(),
        }
    }
}

/// Structured output returned by [`SwarmAgent::execute_turn`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SwarmTurnOutput {
    /// Originating agent ID.
    pub agent_id: AgentId,
    /// Primary response message produced by the agent.
    pub message: Message,
    /// Optional deliverable artifacts emitted during this turn.
    pub artifacts: Vec<Artifact>,
    /// Key-value updates to merge into the shared [`ContextVariables`].
    pub context_updates: ContextVariables,
    /// Next control-flow action (`Respond`, `Handoff`, or `Terminate`).
    pub action: SwarmTurnAction,
    /// Self-reported confidence score in `[0.0, 1.0]`.
    pub confidence: f64,
    /// Resource consumption metrics for this turn.
    pub usage: TokenUsageDelta,
}

impl SwarmTurnOutput {
    /// Creates a standard `Respond` output carrying a text reply.
    pub fn text_reply(agent_id: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            agent_id: agent_id.into(),
            message: Message::agent_text(text),
            artifacts: Vec::new(),
            context_updates: ContextVariables::new(),
            action: SwarmTurnAction::Respond,
            confidence: 0.85,
            usage: TokenUsageDelta::default(),
        }
    }

    /// Creates a `Handoff` turn output transferring execution to `target_agent`.
    pub fn handoff_to(
        agent_id: impl Into<String>,
        target_agent: impl Into<String>,
        note: impl Into<String>,
        reason: Option<String>,
    ) -> Self {
        Self {
            agent_id: agent_id.into(),
            message: Message::agent_text(note),
            artifacts: Vec::new(),
            context_updates: ContextVariables::new(),
            action: SwarmTurnAction::Handoff {
                target_agent: target_agent.into(),
                reason,
            },
            confidence: 0.9,
            usage: TokenUsageDelta::default(),
        }
    }

    /// Attaches context variable updates to this turn output.
    pub fn with_context_updates(mut self, updates: ContextVariables) -> Self {
        self.context_updates = updates;
        self
    }

    /// Attaches token/latency accounting metrics to this turn output.
    pub fn with_usage(mut self, usage: TokenUsageDelta) -> Self {
        self.usage = usage;
        self
    }

    /// Sets the self-reported confidence score (clamped to `[0.0, 1.0]`).
    pub fn with_confidence(mut self, confidence: f64) -> Self {
        self.confidence = confidence.clamp(0.0, 1.0);
        self
    }
}

/// Unified asynchronous interface implemented by local or remote A2A-backed swarm participants.
#[async_trait]
pub trait SwarmAgent: Send + Sync + 'static {
    /// Unique identifier of this agent within the topology roster.
    fn id(&self) -> &str;

    /// Human-readable display name.
    fn name(&self) -> &str;

    /// Advertised skills used for capability matching, bidding, and dynamic speaker selection.
    fn skills(&self) -> &[AgentSkill];

    /// Optional short role persona description for supervisor and group-chat prompts.
    fn role_description(&self) -> &str {
        ""
    }

    /// Executes one reasoning / tool / A2A turn.
    async fn execute_turn(&self, input: SwarmTurnInput) -> A2aResult<SwarmTurnOutput>;
}

type SyncTurnFn = dyn Fn(&SwarmTurnInput) -> A2aResult<SwarmTurnOutput> + Send + Sync + 'static;

/// Ergonomic closure-backed [`SwarmAgent`] adapter for deterministic strategies, adapters, and tests.
pub struct FunctionalSwarmAgent {
    id: String,
    name: String,
    role: String,
    skills: Vec<AgentSkill>,
    handler: Arc<SyncTurnFn>,
}

impl FunctionalSwarmAgent {
    /// Constructs a new [`FunctionalSwarmAgent`] with advertised skills and synchronous handler closure.
    pub fn new<F>(
        id: impl Into<String>,
        name: impl Into<String>,
        skills: Vec<AgentSkill>,
        handler: F,
    ) -> Self
    where
        F: Fn(&SwarmTurnInput) -> A2aResult<SwarmTurnOutput> + Send + Sync + 'static,
    {
        Self {
            id: id.into(),
            name: name.into(),
            role: String::new(),
            skills,
            handler: Arc::new(handler),
        }
    }

    /// Attaches a human-readable role persona description.
    pub fn with_role(mut self, role: impl Into<String>) -> Self {
        self.role = role.into();
        self
    }
}

#[async_trait]
impl SwarmAgent for FunctionalSwarmAgent {
    fn id(&self) -> &str {
        &self.id
    }

    fn name(&self) -> &str {
        &self.name
    }

    fn skills(&self) -> &[AgentSkill] {
        &self.skills
    }

    fn role_description(&self) -> &str {
        &self.role
    }

    async fn execute_turn(&self, input: SwarmTurnInput) -> A2aResult<SwarmTurnOutput> {
        (self.handler)(&input)
    }
}

/// Audit trace record captured for every agent execution step across any orchestration topology.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ExecutionStepTrace {
    /// Zero-based step number.
    pub step_index: usize,
    /// Topology pattern name (`"handoff"`, `"supervisor"`, `"group_chat"`, `"pipeline"`, `"contract_net"`).
    pub topology: String,
    /// Executing agent ID.
    pub agent_id: AgentId,
    /// Timestamp when the step finished (epoch milliseconds).
    pub timestamp_ms: i64,
    /// Text summary emitted by the agent.
    pub output_preview: String,
    /// Control action taken.
    pub action: SwarmTurnAction,
    /// Token and latency accounting for this step.
    pub usage: TokenUsageDelta,
}

impl ExecutionStepTrace {
    /// Creates a trace record from a completed [`SwarmTurnOutput`].
    pub fn from_output(
        step_index: usize,
        topology: impl Into<String>,
        output: &SwarmTurnOutput,
    ) -> Self {
        let full_text = output.message.combined_text();
        let preview = truncate_utf8_safe(&full_text, 240);
        Self {
            step_index,
            topology: topology.into(),
            agent_id: output.agent_id.clone(),
            timestamp_ms: epoch_ms_now(),
            output_preview: preview,
            action: output.action.clone(),
            usage: output.usage,
        }
    }
}

/// Roster of named [`SwarmAgent`] instances shared by topology coordinators.
#[derive(Default, Clone)]
pub struct AgentRoster {
    agents: BTreeMap<AgentId, Arc<dyn SwarmAgent>>,
}

impl AgentRoster {
    /// Creates an empty [`AgentRoster`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers an agent, rejecting duplicate IDs.
    pub fn register(&mut self, agent: Arc<dyn SwarmAgent>) -> A2aResult<()> {
        let id = agent.id().trim().to_owned();
        if id.is_empty() {
            return Err(A2aError::Orchestration(
                "cannot register agent with empty ID".to_owned(),
            ));
        }
        if self.agents.contains_key(&id) {
            return Err(A2aError::Orchestration(format!(
                "duplicate agent ID `{id}` in roster"
            )));
        }
        self.agents.insert(id, agent);
        Ok(())
    }

    /// Looks up an agent by ID.
    pub fn get(&self, agent_id: &str) -> Option<Arc<dyn SwarmAgent>> {
        self.agents.get(agent_id).cloned()
    }

    /// Looks up an agent by ID or returns an [`A2aError::Orchestration`].
    pub fn require(&self, agent_id: &str) -> A2aResult<Arc<dyn SwarmAgent>> {
        self.get(agent_id).ok_or_else(|| {
            A2aError::Orchestration(format!("agent `{agent_id}` is not registered in roster"))
        })
    }

    /// Ordered slice of all registered agent IDs.
    pub fn agent_ids(&self) -> Vec<AgentId> {
        self.agents.keys().cloned().collect()
    }

    /// Iterates over all `(AgentId, Arc<dyn SwarmAgent>)` pairs in deterministic key order.
    pub fn iter(&self) -> impl Iterator<Item = (&AgentId, &Arc<dyn SwarmAgent>)> {
        self.agents.iter()
    }

    /// Total number of registered agents.
    pub fn len(&self) -> usize {
        self.agents.len()
    }

    /// Returns `true` if the roster has no registered agents.
    pub fn is_empty(&self) -> bool {
        self.agents.is_empty()
    }
}

/// Truncates `text` to at most `max_chars` Unicode scalar values on valid UTF-8 char boundaries.
pub fn truncate_utf8_safe(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut out: String = text.chars().take(max_chars).collect();
    out.push_str("...");
    out
}
