use std::collections::BTreeMap;
use std::fmt;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Canonical result alias across the `workflow_graph` engine.
pub type WorkflowResult<T> = Result<T, WorkflowError>;

/// High-level operational classification for errors emitted during compilation,
/// channel reduction, state storage, or superstep execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorClass {
    /// Graph definition or static topology constraint violation; never retryable.
    TopologyViolation,
    /// Invalid channel write, conflict, schema mismatch, or reducer failure.
    InvalidStateUpdate,
    /// Cooperative cancellation triggered externally or by sibling failure.
    Cancelled,
    /// Wall-clock deadline or node/superstep timeout exceeded.
    TimedOut,
    /// Step, invocation, token, or cost budget exhausted.
    CapacityExceeded,
    /// Transient node failure eligible for retry or circuit-breaker handling.
    Transient,
    /// Deterministic application/logic failure inside a node or router.
    Deterministic,
    /// Persistence, checkpointing, serialization, or journal corruption issue.
    StorageFailure,
    /// Execution halted intentionally for human-in-the-loop interrupt/approval.
    Interrupted,
}

impl ErrorClass {
    /// Returns true if an automated retry policy may reasonably re-attempt the operation.
    pub fn is_retryable(self) -> bool {
        matches!(self, Self::Transient | Self::TimedOut)
    }

    /// Returns true if the failure represents a terminal control-flow halt rather than a bug.
    pub fn is_control_flow_halt(self) -> bool {
        matches!(self, Self::Cancelled | Self::Interrupted)
    }

    /// Canonical machine-readable code prefix for telemetry and structured logs.
    pub fn code_prefix(self) -> &'static str {
        match self {
            Self::TopologyViolation => "WF_TOPOLOGY",
            Self::InvalidStateUpdate => "WF_CHANNEL",
            Self::Cancelled => "WF_CANCELLED",
            Self::TimedOut => "WF_TIMEOUT",
            Self::CapacityExceeded => "WF_BUDGET",
            Self::Transient => "WF_TRANSIENT",
            Self::Deterministic => "WF_DETERMINISTIC",
            Self::StorageFailure => "WF_STORAGE",
            Self::Interrupted => "WF_INTERRUPTED",
        }
    }
}

impl fmt::Display for ErrorClass {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.code_prefix())
    }
}

/// Phase within a Pregel BSP superstep where an error originated.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SuperstepPhase {
    GraphCompilation,
    StateInitialization,
    FrontierPlanning,
    BarrierSynchronization,
    NodeExecution,
    ChannelReduction,
    StateCommit,
    EdgeRouting,
    ObserverHook,
    Persistence,
}

impl fmt::Display for SuperstepPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::GraphCompilation => "graph_compilation",
            Self::StateInitialization => "state_initialization",
            Self::FrontierPlanning => "frontier_planning",
            Self::BarrierSynchronization => "barrier_synchronization",
            Self::NodeExecution => "node_execution",
            Self::ChannelReduction => "channel_reduction",
            Self::StateCommit => "state_commit",
            Self::EdgeRouting => "edge_routing",
            Self::ObserverHook => "observer_hook",
            Self::Persistence => "persistence",
        };
        f.write_str(label)
    }
}

/// Structured execution coordinates attached to runtime errors for pinpoint diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct ErrorContext {
    pub workflow_id: Option<String>,
    pub run_id: Option<String>,
    pub superstep: Option<u64>,
    pub node_id: Option<String>,
    pub channel_key: Option<String>,
    pub phase: Option<SuperstepPhase>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, String>,
}

impl ErrorContext {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_workflow(mut self, workflow_id: impl Into<String>) -> Self {
        self.workflow_id = Some(workflow_id.into());
        self
    }

    pub fn with_run(mut self, run_id: impl Into<String>) -> Self {
        self.run_id = Some(run_id.into());
        self
    }

    pub fn with_superstep(mut self, superstep: u64) -> Self {
        self.superstep = Some(superstep);
        self
    }

    pub fn with_node(mut self, node_id: impl Into<String>) -> Self {
        self.node_id = Some(node_id.into());
        self
    }

    pub fn with_channel(mut self, channel_key: impl Into<String>) -> Self {
        self.channel_key = Some(channel_key.into());
        self
    }

    pub fn with_phase(mut self, phase: SuperstepPhase) -> Self {
        self.phase = Some(phase);
        self
    }

    pub fn with_attr(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.attributes.insert(key.into(), value.into());
        self
    }

    pub fn is_empty(&self) -> bool {
        self.workflow_id.is_none()
            && self.run_id.is_none()
            && self.superstep.is_none()
            && self.node_id.is_none()
            && self.channel_key.is_none()
            && self.phase.is_none()
            && self.attributes.is_empty()
    }
}

impl fmt::Display for ErrorContext {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut parts = Vec::new();
        if let Some(wf) = &self.workflow_id {
            parts.push(format!("workflow={wf}"));
        }
        if let Some(run) = &self.run_id {
            parts.push(format!("run={run}"));
        }
        if let Some(step) = self.superstep {
            parts.push(format!("superstep={step}"));
        }
        if let Some(node) = &self.node_id {
            parts.push(format!("node={node}"));
        }
        if let Some(ch) = &self.channel_key {
            parts.push(format!("channel={ch}"));
        }
        if let Some(phase) = self.phase {
            parts.push(format!("phase={phase}"));
        }
        for (k, v) in &self.attributes {
            parts.push(format!("{k}={v}"));
        }
        write!(f, "[{}]", parts.join(", "))
    }
}

/// Static graph structure and compilation failures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
pub enum TopologyError {
    #[error("invalid identifier `{value}` for {kind}: {reason}")]
    InvalidIdentifier {
        kind: String,
        value: String,
        reason: String,
    },

    #[error("reserved node identifier `{node_id}` cannot be registered as an executable handler")]
    ReservedNodeId { node_id: String },

    #[error("duplicate node registration for `{node_id}`")]
    DuplicateNode { node_id: String },

    #[error("duplicate channel registration for `{channel}`")]
    DuplicateChannel { channel: String },

    #[error("graph `{workflow_id}` contains no executable user nodes")]
    EmptyGraph { workflow_id: String },

    #[error("graph `{workflow_id}` has no outgoing entry edge from `__start__`")]
    MissingEntryPoint { workflow_id: String },

    #[error("graph `{workflow_id}` has no reachable path to `__end__`")]
    MissingExitPath { workflow_id: String },

    #[error("edge references unknown {endpoint} node `{node_id}`")]
    UnknownNodeReference {
        endpoint: String,
        node_id: String,
    },

    #[error("self-loop on node `{node_id}` is disallowed without a conditional exit router")]
    UnconditionalSelfLoop { node_id: String },

    #[error("unreachable nodes from `__start__`: {nodes:?}")]
    UnreachableNodes { nodes: Vec<String> },

    #[error("dead-end nodes with no path to `__end__`: {nodes:?}")]
    DeadEndNodes { nodes: Vec<String> },

    #[error("cycle detected under acyclic policy: {cycle_path:?}")]
    DisallowedCycle { cycle_path: Vec<String> },

    #[error("livelock strongly connected component has no exit edge toward `__end__`: {scc:?}")]
    InescapableCycle { scc: Vec<String> },

    #[error("cycle nesting depth {depth} exceeds configured maximum {max_depth}")]
    MaxCycleDepthExceeded { depth: usize, max_depth: usize },

    #[error("conditional router on `{source_node}` has empty branch mapping table")]
    EmptyConditionalBranches { source_node: String },

    #[error("barrier target `{target}` requires unreachable or empty source set: {missing_sources:?}")]
    UnsatisfiableBarrier {
        target: String,
        missing_sources: Vec<String>,
    },

    #[error("ephemeral barrier channel `{channel}` lists unknown producer node `{producer}`")]
    UnknownBarrierProducer { channel: String, producer: String },
}

/// Typed state channel, reducer, and schema validation errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
pub enum ChannelError {
    #[error("unknown state channel `{channel}`")]
    UnknownChannel { channel: String },

    #[error("channel `{channel}` received {writer_count} concurrent writes in superstep {superstep} ({writers:?}), violating single-writer LastValue policy")]
    ConcurrentWriteConflict {
        channel: String,
        superstep: u64,
        writer_count: usize,
        writers: Vec<String>,
    },

    #[error("channel `{channel}` map key collision on `{key}` between writers")]
    MapKeyCollision { channel: String, key: String },

    #[error("channel `{channel}` value violates schema expectation (expected {expected}, got {actual})")]
    SchemaTypeMismatch {
        channel: String,
        expected: String,
        actual: String,
    },

    #[error("channel `{channel}` has no value initialized")]
    UninitializedChannel { channel: String },

    #[error("ephemeral barrier `{channel}` received write from unexpected producer `{writer}` (expected one of {expected:?})")]
    UnexpectedBarrierProducer {
        channel: String,
        writer: String,
        expected: Vec<String>,
    },

    #[error("ephemeral barrier `{channel}` received duplicate contribution from `{writer}` in superstep {superstep}")]
    DuplicateBarrierContribution {
        channel: String,
        writer: String,
        superstep: u64,
    },

    #[error("custom reducer on channel `{channel}` failed: {reason}")]
    ReducerFailed { channel: String, reason: String },

    #[error("state serialization/projection failed: {reason}")]
    ProjectionFailed { reason: String },
}

/// Timeout, cancellation, and resource quota budget errors.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
pub enum BudgetError {
    #[error("workflow execution cancelled: {reason}")]
    Cancelled { reason: String },

    #[error("workflow deadline exceeded after {elapsed_ms}ms (limit {limit_ms}ms)")]
    WorkflowTimeout { elapsed_ms: u64, limit_ms: u64 },

    #[error("superstep {superstep} timed out after {elapsed_ms}ms (limit {limit_ms}ms)")]
    SuperstepTimeout {
        superstep: u64,
        elapsed_ms: u64,
        limit_ms: u64,
    },

    #[error("node `{node_id}` timed out in superstep {superstep} after {limit_ms}ms")]
    NodeTimeout {
        node_id: String,
        superstep: u64,
        limit_ms: u64,
    },

    #[error("maximum superstep limit ({max_supersteps}) reached without converging to `__end__`")]
    MaxSuperstepsExceeded { max_supersteps: u64 },

    #[error("maximum node invocation budget ({max_invocations}) exhausted (used {used})")]
    MaxNodeInvocationsExceeded { used: u64, max_invocations: u64 },

    #[error("token budget exhausted: requested {requested}, remaining {remaining} of {limit}")]
    TokenBudgetExhausted {
        requested: u64,
        remaining: u64,
        limit: u64,
    },

    #[error("compute cost budget exhausted: used {used_micros} micro-units, limit {limit_micros}")]
    CostBudgetExhausted {
        used_micros: u64,
        limit_micros: u64,
    },
}

impl BudgetError {
    pub fn node_timeout(node_id: impl Into<String>, superstep: u64, limit: Duration) -> Self {
        Self::NodeTimeout {
            node_id: node_id.into(),
            superstep,
            limit_ms: limit.as_millis().try_into().unwrap_or(u64::MAX),
        }
    }
}

/// Runtime node, routing, observer, or multi-error execution failures.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Error)]
pub enum ExecutionError {
    #[error("node `{node_id}` failed during superstep {superstep}: {message}")]
    NodeFailed {
        node_id: String,
        superstep: u64,
        retryable: bool,
        message: String,
    },

    #[error("node `{node_id}` task panicked or aborted unexpectedly: {details}")]
    NodeTaskJoinError { node_id: String, details: String },

    #[error("conditional router on `{source_node}` returned undeclared branch key `{branch_key}` (valid keys: {valid_keys:?})")]
    InvalidRouteBranch {
        source_node: String,
        branch_key: String,
        valid_keys: Vec<String>,
    },

    #[error("conditional router on `{source_node}` failed: {message}")]
    RouterEvaluationFailed {
        source_node: String,
        message: String,
    },

    #[error("explicit target `{target_node}` emitted by `{source_node}` does not exist in compiled graph")]
    UnknownDynamicTarget {
        source_node: String,
        target_node: String,
    },

    #[error("workflow halted on human-in-the-loop interrupt at node `{node_id}` (interrupt_id={interrupt_id}): {prompt}")]
    Interrupted {
        interrupt_id: String,
        node_id: String,
        superstep: u64,
        prompt: String,
    },

    #[error("multiple nodes ({count}) failed in superstep {superstep}: {summaries:?}")]
    AggregateSuperstepFailure {
        superstep: u64,
        count: usize,
        summaries: Vec<String>,
    },

    #[error("persistence or checkpoint operation failed: {message}")]
    PersistenceFailed { message: String },

    #[error("internal runtime invariant violated: {invariant}")]
    InternalInvariant { invariant: String },
}

/// Unified top-level error type across all `workflow_graph` subsystems.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum WorkflowError {
    Topology {
        source: TopologyError,
        context: Box<ErrorContext>,
    },
    Channel {
        source: ChannelError,
        context: Box<ErrorContext>,
    },
    Budget {
        source: BudgetError,
        context: Box<ErrorContext>,
    },
    Execution {
        source: ExecutionError,
        context: Box<ErrorContext>,
    },
}

impl fmt::Display for WorkflowError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Topology { source, .. } => write!(f, "topology error: {source}"),
            Self::Channel { source, .. } => write!(f, "channel error: {source}"),
            Self::Budget { source, .. } => write!(f, "budget error: {source}"),
            Self::Execution { source, .. } => write!(f, "execution error: {source}"),
        }
    }
}

impl std::error::Error for WorkflowError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Topology { source, .. } => Some(source),
            Self::Channel { source, .. } => Some(source),
            Self::Budget { source, .. } => Some(source),
            Self::Execution { source, .. } => Some(source),
        }
    }
}

impl WorkflowError {
    pub fn topology(source: TopologyError) -> Self {
        Self::Topology {
            source,
            context: Box::new(ErrorContext::new().with_phase(SuperstepPhase::GraphCompilation)),
        }
    }

    pub fn channel(source: ChannelError) -> Self {
        Self::Channel {
            source,
            context: Box::new(ErrorContext::new().with_phase(SuperstepPhase::ChannelReduction)),
        }
    }

    pub fn budget(source: BudgetError) -> Self {
        Self::Budget {
            source,
            context: Box::new(ErrorContext::new()),
        }
    }

    pub fn execution(source: ExecutionError) -> Self {
        Self::Execution {
            source,
            context: Box::new(ErrorContext::new().with_phase(SuperstepPhase::NodeExecution)),
        }
    }

    pub fn node_failed(
        node_id: impl Into<String>,
        superstep: u64,
        retryable: bool,
        message: impl Into<String>,
    ) -> Self {
        let node = node_id.into();
        Self::Execution {
            source: ExecutionError::NodeFailed {
                node_id: node.clone(),
                superstep,
                retryable,
                message: message.into(),
            },
            context: Box::new(
                ErrorContext::new()
                    .with_node(node)
                    .with_superstep(superstep)
                    .with_phase(SuperstepPhase::NodeExecution),
            ),
        }
    }

    pub fn persistence(message: impl Into<String>) -> Self {
        Self::Execution {
            source: ExecutionError::PersistenceFailed {
                message: message.into(),
            },
            context: Box::new(ErrorContext::new().with_phase(SuperstepPhase::Persistence)),
        }
    }

    /// Attach or enrich the `ErrorContext` via a closure.
    pub fn map_context(mut self, f: impl FnOnce(ErrorContext) -> ErrorContext) -> Self {
        match &mut self {
            Self::Topology { context, .. }
            | Self::Channel { context, .. }
            | Self::Budget { context, .. }
            | Self::Execution { context, .. } => {
                let updated = f((**context).clone());
                **context = updated;
            }
        }
        self
    }

    pub fn context(&self) -> &ErrorContext {
        match self {
            Self::Topology { context, .. }
            | Self::Channel { context, .. }
            | Self::Budget { context, .. }
            | Self::Execution { context, .. } => context,
        }
    }

    pub fn class(&self) -> ErrorClass {
        match self {
            Self::Topology { .. } => ErrorClass::TopologyViolation,
            Self::Channel { .. } => ErrorClass::InvalidStateUpdate,
            Self::Budget { source, .. } => match source {
                BudgetError::Cancelled { .. } => ErrorClass::Cancelled,
                BudgetError::WorkflowTimeout { .. }
                | BudgetError::SuperstepTimeout { .. }
                | BudgetError::NodeTimeout { .. } => ErrorClass::TimedOut,
                BudgetError::MaxSuperstepsExceeded { .. }
                | BudgetError::MaxNodeInvocationsExceeded { .. }
                | BudgetError::TokenBudgetExhausted { .. }
                | BudgetError::CostBudgetExhausted { .. } => ErrorClass::CapacityExceeded,
            },
            Self::Execution { source, .. } => match source {
                ExecutionError::NodeFailed { retryable, .. } => {
                    if *retryable {
                        ErrorClass::Transient
                    } else {
                        ErrorClass::Deterministic
                    }
                }
                ExecutionError::Interrupted { .. } => ErrorClass::Interrupted,
                ExecutionError::PersistenceFailed { .. } => ErrorClass::StorageFailure,
                ExecutionError::NodeTaskJoinError { .. }
                | ExecutionError::InvalidRouteBranch { .. }
                | ExecutionError::RouterEvaluationFailed { .. }
                | ExecutionError::UnknownDynamicTarget { .. }
                | ExecutionError::AggregateSuperstepFailure { .. }
                | ExecutionError::InternalInvariant { .. } => ErrorClass::Deterministic,
            },
        }
    }

    pub fn is_retryable(&self) -> bool {
        self.class().is_retryable()
    }

    pub fn diagnostic_report(&self) -> String {
        let ctx = self.context();
        if ctx.is_empty() {
            format!("[{}] {}", self.class(), self)
        } else {
            format!("[{}] {} {}", self.class(), self, ctx)
        }
    }
}

impl From<TopologyError> for WorkflowError {
    fn from(err: TopologyError) -> Self {
        Self::topology(err)
    }
}

impl From<ChannelError> for WorkflowError {
    fn from(err: ChannelError) -> Self {
        Self::channel(err)
    }
}

impl From<BudgetError> for WorkflowError {
    fn from(err: BudgetError) -> Self {
        Self::budget(err)
    }
}

impl From<ExecutionError> for WorkflowError {
    fn from(err: ExecutionError) -> Self {
        Self::execution(err)
    }
}

impl From<serde_json::Error> for WorkflowError {
    fn from(err: serde_json::Error) -> Self {
        Self::channel(ChannelError::ProjectionFailed {
            reason: err.to_string(),
        })
    }
}
