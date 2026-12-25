#![forbid(unsafe_code)]
//! LangGraph & Temporal-inspired stateful graph and durable workflow execution engine.
//!
//! Core foundation submodules:
//! - [`types`]: Validated identifiers (`WorkflowId`, `RunId`, `NodeId`, `ChannelKey`),
//!   canonical SHA-256 `StateFingerprint`, `StatePatch`, and automatic `TypedState` projection.
//! - [`error`]: Structured error taxonomy (`WorkflowError`, `ErrorClass`, `ErrorContext`).
//! - [`channels`] & [`sync_channels`]: Pregel/LangGraph typed state channels and deterministic
//!   multi-writer reducers (`LastValueChannel`, `AppendListChannel`, `MergeMapChannel`,
//!   `TopicChannel`, `EphemeralBarrierChannel`, `BinaryReducerChannel`).
//! - [`state_store`]: Copy-on-write transactional `ChannelRegistry`, race-free `GraphStateView`,
//!   `StateDiff`, and serializable `RegistryCheckpoint`.
//! - [`registry`]: Typed async node closures, dynamic `RoutingDirective`s, `ConditionalRouter`s,
//!   and multi-source `BarrierEdge`s.
//! - [`topology`]: Static DAG and bounded-cycle graph analyzer (Tarjan SCCs, livelock detection,
//!   Kahn topological sort, longest-path layer depth, and iterative forward dominators).

pub mod channels;
pub mod error;
pub mod registry;
pub mod state_store;
pub mod sync_channels;
pub mod topology;
pub mod types;

pub use channels::{
    AppendListChannel, ChannelCheckpointEnvelope, ChannelKind, LastValueChannel,
    LastValueConflictPolicy, ListDedupPolicy, ListWriteMode, MapMergePolicy, MergeMapChannel,
    StateChannel,
};
pub use error::{
    BudgetError, ChannelError, ErrorClass, ErrorContext, ExecutionError, SuperstepPhase,
    TopologyError, WorkflowError, WorkflowResult,
};
pub use registry::{
    BarrierEdge, ConditionalEdgeGroup, ConditionalRouter, NodeEdgeRegistry, NodeExecutionOutput,
    NodeExecutionRequest, RawClosureNode, RawNodeHandler, RegisteredNode, RouteSelection,
    RoutingDirective, StaticEdge, SyncViewRouter, TypedClosureNode, TypedDirectiveClosureNode,
    TypedSyncRouter,
};
pub use state_store::{
    ChannelDelta, ChannelRegistry, GraphStateView, RegistryCheckpoint, StateDiff,
    ValueTypeConstraint,
};
pub use sync_channels::{
    BinaryReduceFn, BinaryReducerChannel, EphemeralBarrierChannel, TopicChannel, TopicMessage,
};
pub use topology::{CyclePolicy, CyclicComponent, TopologyReport, TopologyValidator};
pub use types::{
    ChannelKey, ChannelWrite, END_NODE, MAX_IDENTIFIER_LEN, NodeExecutionMetric, NodeId,
    NodeMetadata, RunId, RunStatus, START_NODE, StateFingerprint, StatePatch, StateVersion,
    SuperstepIndex, SuperstepMetrics, TypedState, WorkflowId, canonicalize_json, current_epoch_ms,
};
