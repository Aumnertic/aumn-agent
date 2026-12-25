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
pub mod dead_letter;
pub mod dsl;
pub mod durable_runner;
pub mod error;
pub mod event_journal;
pub mod expr_eval;
pub mod graph;
pub mod human_interrupt;
pub mod map_reduce;
pub mod observer;
pub mod pregel;
pub mod profiler;
pub mod registry;
pub mod resilience;
pub mod saga;
pub mod state_store;
pub mod streaming;
pub mod subgraph;
pub mod sync_channels;
pub mod templates_collective;
pub mod templates_common;
pub mod templates_single;
pub mod time_travel;
pub mod topology;
pub mod types;
pub mod visualizer;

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
pub use dead_letter::{
    DeadLetterEntry, DeadLetterInspector, DeadLetterQueueStore, DlqFailureCluster, DlqFilter,
    DlqInspectionReport, DlqItemStatus, InMemoryDeadLetterStore, SqliteDeadLetterStore,
};
pub use dsl::{
    ClosureDslHostHandler, DslBarrierEdgeSpec, DslBudgetSpec, DslChannelSpec,
    DslConditionalEdgeSpec, DslFormat, DslHostHandler, DslHostRegistry, DslInterruptGateSpec,
    DslNodeOperation, DslNodeSpec, DslRetrySpec, DslRouteRuleSpec, DslStaticEdgeSpec,
    WorkflowDslCompiler, WorkflowDslSpec,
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
pub use expr_eval::{
    BinaryOperator, CompiledExpression, CompiledRouteRule, ExprNode, ExpressionRouter,
    MAX_EXPR_DEPTH, MAX_EXPR_EVAL_STEPS, PathStep, UnaryOperator, is_truthy,
};
pub use graph::{CompiledGraph, CompiledGraphPlan, StateGraph};
pub use human_interrupt::{
    ApprovalInboxStore, ApprovalTicket, ApprovalTicketStatus, BreakpointCondition,
    BreakpointWrappedNode, HumanApprovalDecision, HumanInTheLoopController,
    InMemoryApprovalInboxStore, InterruptResolutionOutcome, InterruptSeverity, ReviewerVote,
    SqliteApprovalInboxStore,
};
pub use map_reduce::{
    ClosureShardMapper, CompletedShard, DynamicMapReduceNode, FanInQuorumPolicy, MapReduceSummary,
    SendPacket, ShardMapper, ShardTelemetry, ShardWorkerContext, ShardWorkerOutput,
    SubgraphShardMapper,
};
pub use observer::{
    InMemoryTraceObserver, LifecycleTraceEvent, ObserverChain, SuperstepObserver,
};
pub use pregel::{
    ExecutionConfig, FailurePolicy, PendingInterrupt, PregelRuntime, SingleStepOutcome,
    WorkflowExecutionReport, WorkflowRunCheckpoint,
};
pub use profiler::{
    ExecutionTimelineProfiler, ExecutionTimelineReport, NodeLatencyProfile, ProfiledNodeSpan,
    ProfiledSuperstepSpan,
};
pub use registry::{
    BarrierEdge, ConditionalEdgeGroup, ConditionalRouter, NodeEdgeRegistry, NodeExecutionOutput,
    NodeExecutionRequest, RawClosureNode, RawNodeHandler, RegisteredNode, RouteSelection,
    RoutingDirective, StaticEdge, SyncViewRouter, TypedClosureNode, TypedDirectiveClosureNode,
    TypedSyncRouter,
};
pub use resilience::{
    BackoffSchedule, CircuitBreakerPolicy, CircuitBreakerStatus, FallbackAction,
    NodeCircuitBreaker, NodeRetryPolicy, ResilientNode,
};
pub use saga::{
    ClosureCompensationHandler, CompensationContext, CompensationFailureMode, CompensationHandler,
    CompensationOutcome, CompensationRetryPolicy, ExecutedCompensationRecord, RollbackOrder,
    SagaCoordinator, SagaForwardNode, SagaRollbackReport, SagaRollbackStatus,
};
pub use state_store::{
    ChannelDelta, ChannelRegistry, GraphStateView, RegistryCheckpoint, StateDiff,
    ValueTypeConstraint,
};
pub use streaming::{
    DEFAULT_REPLAY_RING_CAPACITY, DEFAULT_STREAM_CHANNEL_CAPACITY, FilteredStreamReceiver,
    NodeStreamEmitter, StreamEnvelope, StreamMode, StreamSubscriptionFilter,
    StreamingEventBusObserver, WorkflowEventBus,
};
pub use subgraph::{
    DEFAULT_MAX_SUBGRAPH_DEPTH, NamespacedSubgraphObserver, NestedSubgraphInterruptEnvelope,
    SUBGRAPH_DEPTH_META_KEY, SUBGRAPH_RESUME_CHECKPOINT_KEY, SubgraphInputMapping, SubgraphNode,
    SubgraphOutputMapping,
};
pub use sync_channels::{
    BinaryReduceFn, BinaryReducerChannel, EphemeralBarrierChannel, TopicChannel, TopicMessage,
};
pub use templates_collective::{
    DebateJudgeVerdict, DebateJudgeWorkflowState, DebateJudgeWorkflowTemplate, DebateTurnRecord,
    MapReduceResearchState, MapReduceResearchWorkflowTemplate, ResearchEvidenceItem,
    ThoughtTreeNode, TreeSearchWorkflowState, TreeSearchWorkflowTemplate,
};
pub use templates_common::{
    AgentToolCall, AgentToolObservation, HeuristicTemplateBackend, InMemoryTemplateTools,
    PlanStepItem, QualityCritique, ReasoningTurn, TemplateModelBackend, TemplateToolExecutor,
};
pub use templates_single::{
    PlanAndExecuteState, PlanAndExecuteWorkflowTemplate, ReActWorkflowState,
    ReActWorkflowTemplate, ReflexionWorkflowState, ReflexionWorkflowTemplate,
};
pub use time_travel::{
    ChannelDivergence, DeterministicReplayReport, ForkedTimelineHandle, ReplayDivergence,
    StateForkRequest, TimeTravelEngine, TimelineComparisonReport,
};
pub use topology::{CyclePolicy, CyclicComponent, TopologyReport, TopologyValidator};
pub use types::{
    ChannelKey, ChannelWrite, END_NODE, MAX_IDENTIFIER_LEN, NodeExecutionMetric, NodeId,
    NodeMetadata, RunId, RunStatus, START_NODE, StateFingerprint, StatePatch, StateVersion,
    SuperstepIndex, SuperstepMetrics, TypedState, WorkflowId, canonicalize_json, current_epoch_ms,
};
pub use visualizer::{
    DiagramDirection, GraphVisualizer, GraphVisualizerOptions, NodeVisualOverlay,
};
