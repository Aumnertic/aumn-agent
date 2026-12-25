#![forbid(unsafe_code)]
//! LangGraph & Temporal-inspired stateful graph and durable workflow execution engine.
//!
//! Core foundation & durable runtime submodules:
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
//! - [`budget`]: Hierarchical cooperative `CancellationToken` tree, clamped node/superstep/workflow
//!   deadlines, and step/invocation/token/cost quota enforcement.
//! - [`observer`]: Asynchronous `SuperstepObserver` lifecycle hooks and trace collectors.
//! - [`graph`] & [`pregel`]: Fluent `StateGraph<S>` builder, `CompiledGraph<S>`, and Bulk
//!   Synchronous Parallel (BSP) superstep execution runtime.
//! - [`checkpoint_store`], [`event_journal`], & [`durable_runner`]: WAL-mode SQLite checkpoint
//!   persistence, cryptographic SHA-256 hash-chained event journal, deterministic side-effect
//!   memoization, and crash-recoverable `DurableWorkflowRunner`.

pub mod budget;
pub mod channels;
pub mod checkpoint_store;
pub mod durable_runner;
pub mod error;
pub mod event_journal;
pub mod graph;
pub mod observer;
pub mod pregel;
pub mod registry;
pub mod state_store;
pub mod sync_channels;
pub mod topology;
pub mod types;

pub use budget::{
    BudgetController, BudgetUsageSnapshot, CancelReason, DEFAULT_MAX_CONCURRENCY,
    DEFAULT_MAX_SUPERSTEPS, ExecutionBudget,
};
pub use channels::{
    AppendListChannel, ChannelCheckpointEnvelope, ChannelKind, LastValueChannel,
    LastValueConflictPolicy, ListDedupPolicy, ListWriteMode, MapMergePolicy, MergeMapChannel,
    StateChannel,
};
pub use checkpoint_store::{
    AutoCheckpointObserver, CheckpointFilter, CheckpointId, CheckpointRecord,
    CheckpointRetentionPolicy, CheckpointStore, InMemoryCheckpointStore, SqliteCheckpointStore,
};
pub use durable_runner::{
    DeterministicSideEffectRecorder, DurableRunSummary, DurableWorkflowRunner,
};
pub use error::{
    BudgetError, ChannelError, ErrorClass, ErrorContext, ExecutionError, SuperstepPhase,
    TopologyError, WorkflowError, WorkflowResult,
};
pub use event_journal::{
    EventJournal, GENESIS_PREV_HASH, InMemoryEventJournal, JournalEntry, JournalEventPayload,
    JournalSuperstepObserver, JournalVerificationReport, SqliteEventJournal,
    verify_entries_hash_chain,
};
pub use graph::{CompiledGraph, CompiledGraphPlan, StateGraph};
pub use observer::{
    InMemoryTraceObserver, LifecycleTraceEvent, ObserverChain, SuperstepObserver,
};
pub use pregel::{
    ExecutionConfig, FailurePolicy, PendingInterrupt, PregelRuntime, SingleStepOutcome,
    WorkflowExecutionReport, WorkflowRunCheckpoint,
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
