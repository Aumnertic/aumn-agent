use std::collections::{BTreeMap, BTreeSet};
use std::future::Future;
use std::marker::PhantomData;
use std::sync::Arc;

use serde_json::Value;

use crate::workflow_graph::budget::ExecutionBudget;
use crate::workflow_graph::channels::{
    AppendListChannel, BinaryReducerChannel, EphemeralBarrierChannel, LastValueChannel,
    LastValueConflictPolicy, ListDedupPolicy, MapMergePolicy, MergeMapChannel, StateChannel,
    TopicChannel,
};
use crate::workflow_graph::error::{TopologyError, WorkflowResult};
use crate::workflow_graph::pregel::{
    ExecutionConfig, PregelRuntime, SingleStepOutcome, WorkflowExecutionReport,
    WorkflowRunCheckpoint,
};
use crate::workflow_graph::registry::{
    BarrierEdge, ConditionalEdgeGroup, ConditionalRouter, NodeEdgeRegistry, NodeExecutionOutput,
    NodeExecutionRequest, RawClosureNode, RawNodeHandler, RegisteredNode, RouteSelection,
    RoutingDirective, StaticEdge, SyncViewRouter, TypedClosureNode, TypedDirectiveClosureNode,
    TypedSyncRouter,
};
use crate::workflow_graph::state_store::{
    ChannelRegistry, GraphStateView, ValueTypeConstraint,
};
use crate::workflow_graph::topology::{CyclePolicy, TopologyReport, TopologyValidator};
use crate::workflow_graph::types::{ChannelKey, NodeId, NodeMetadata, TypedState, WorkflowId};

/// Immutable precomputed execution plan created by `StateGraph::compile()`.
#[derive(Debug, Clone)]
pub struct CompiledGraphPlan {
    pub workflow_id: WorkflowId,
    pub nodes: BTreeMap<NodeId, RegisteredNode>,
    pub static_out_edges: BTreeMap<NodeId, Vec<StaticEdge>>,
    pub conditional_out_edges: BTreeMap<NodeId, Vec<ConditionalEdgeGroup>>,
    pub barrier_edges: Vec<BarrierEdge>,
    pub channel_prototype: ChannelRegistry,
    pub topology: TopologyReport,
    pub cycle_policy: CyclePolicy,
    pub default_budget: ExecutionBudget,
}

impl CompiledGraphPlan {
    /// Computes the initial superstep-0 active frontier emitted from `__start__`.
    pub async fn resolve_initial_frontier(
        &self,
        initial_view: &GraphStateView,
    ) -> WorkflowResult<BTreeSet<NodeId>> {
        let start = NodeId::start();
        let mut frontier = BTreeSet::new();

        if let Some(edges) = self.static_out_edges.get(&start) {
            for edge in edges {
                if !edge.to.is_end() {
                    frontier.insert(edge.to.clone());
                }
            }
        }

        if let Some(cond_groups) = self.conditional_out_edges.get(&start) {
            for group in cond_groups {
                for target in group.resolve_targets(initial_view).await? {
                    if !target.is_end() {
                        frontier.insert(target);
                    }
                }
            }
        }

        Ok(frontier)
    }
}

/// Fluent LangGraph-inspired builder for constructing typed, stateful workflow graphs.
pub struct StateGraph<S: TypedState = Value> {
    workflow_id: WorkflowId,
    registry: NodeEdgeRegistry,
    channels: ChannelRegistry,
    cycle_policy: CyclePolicy,
    default_budget: ExecutionBudget,
    barrier_seq: usize,
    _state_marker: PhantomData<fn() -> S>,
}

impl<S: TypedState> StateGraph<S> {
    pub fn new(workflow_id: impl Into<String>) -> WorkflowResult<Self> {
        let id = WorkflowId::new(workflow_id)?;
        Ok(Self {
            workflow_id: id,
            registry: NodeEdgeRegistry::new(),
            channels: ChannelRegistry::new(true),
            cycle_policy: CyclePolicy::default(),
            default_budget: ExecutionBudget::default(),
            barrier_seq: 0,
            _state_marker: PhantomData,
        })
    }

    pub fn with_cycle_policy(mut self, policy: CyclePolicy) -> Self {
        self.cycle_policy = policy;
        self
    }

    pub fn with_strict_channels(mut self, strict: bool) -> Self {
        self.channels.set_allow_implicit_channels(!strict);
        self
    }

    pub fn with_default_budget(mut self, budget: ExecutionBudget) -> Self {
        self.default_budget = budget;
        self
    }

    /// Registers any custom `StateChannel` implementation.
    pub fn add_channel(&mut self, channel: Box<dyn StateChannel>) -> WorkflowResult<&mut Self> {
        if self.channels.contains_channel(channel.key()) {
            return Err(TopologyError::DuplicateChannel {
                channel: channel.key().as_str().to_owned(),
            }
            .into());
        }
        self.channels.register_channel(channel);
        Ok(self)
    }

    pub fn add_constrained_channel(
        &mut self,
        channel: Box<dyn StateChannel>,
        constraint: ValueTypeConstraint,
    ) -> WorkflowResult<&mut Self> {
        if self.channels.contains_channel(channel.key()) {
            return Err(TopologyError::DuplicateChannel {
                channel: channel.key().as_str().to_owned(),
            }
            .into());
        }
        self.channels
            .register_channel_with_constraint(channel, constraint);
        Ok(self)
    }

    pub fn add_last_value_channel(
        &mut self,
        name: impl Into<String>,
        conflict_policy: LastValueConflictPolicy,
    ) -> WorkflowResult<&mut Self> {
        let key = ChannelKey::new(name)?;
        let ch = LastValueChannel::new(key).with_conflict_policy(conflict_policy);
        self.add_channel(Box::new(ch))
    }

    pub fn add_append_list_channel(
        &mut self,
        name: impl Into<String>,
        dedup: ListDedupPolicy,
        max_items: Option<usize>,
    ) -> WorkflowResult<&mut Self> {
        let key = ChannelKey::new(name)?;
        let mut ch = AppendListChannel::new(key).with_dedup(dedup);
        if let Some(cap) = max_items {
            ch = ch.with_max_items(cap);
        }
        self.add_channel(Box::new(ch))
    }

    pub fn add_merge_map_channel(
        &mut self,
        name: impl Into<String>,
        policy: MapMergePolicy,
    ) -> WorkflowResult<&mut Self> {
        let key = ChannelKey::new(name)?;
        let ch = MergeMapChannel::new(key).with_policy(policy);
        self.add_channel(Box::new(ch))
    }

    pub fn add_topic_channel(
        &mut self,
        name: impl Into<String>,
        retention_supersteps: u64,
    ) -> WorkflowResult<&mut Self> {
        let key = ChannelKey::new(name)?;
        let ch = TopicChannel::new(key).with_retention_supersteps(retention_supersteps);
        self.add_channel(Box::new(ch))
    }

    pub fn add_ephemeral_barrier_channel<I, N>(
        &mut self,
        name: impl Into<String>,
        expected_producers: I,
    ) -> WorkflowResult<&mut Self>
    where
        I: IntoIterator<Item = N>,
        N: Into<String>,
    {
        let key = ChannelKey::new(name)?;
        let mut producers = BTreeSet::new();
        for p in expected_producers {
            producers.insert(NodeId::user(p)?);
        }
        let ch = EphemeralBarrierChannel::new(key, producers);
        self.add_channel(Box::new(ch))
    }

    pub fn add_binary_reducer_channel<F>(
        &mut self,
        name: impl Into<String>,
        initial: Option<Value>,
        reducer: F,
    ) -> WorkflowResult<&mut Self>
    where
        F: Fn(&Value, &Value) -> WorkflowResult<Value> + Send + Sync + 'static,
    {
        let key = ChannelKey::new(name)?;
        let ch = BinaryReducerChannel::new(key, initial, reducer);
        self.add_channel(Box::new(ch))
    }

    /// Registers a typed async node handler `async fn(S, NodeExecutionRequest) -> WorkflowResult<S>`.
    pub fn add_node<F, Fut>(
        &mut self,
        node_id: impl Into<String>,
        handler: F,
    ) -> WorkflowResult<&mut Self>
    where
        F: Fn(S, NodeExecutionRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = WorkflowResult<S>> + Send + 'static,
    {
        self.add_node_with_meta(node_id, NodeMetadata::default(), handler)
    }

    pub fn add_node_with_meta<F, Fut>(
        &mut self,
        node_id: impl Into<String>,
        metadata: NodeMetadata,
        handler: F,
    ) -> WorkflowResult<&mut Self>
    where
        F: Fn(S, NodeExecutionRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = WorkflowResult<S>> + Send + 'static,
    {
        let id = NodeId::user(node_id)?;
        let registered = RegisteredNode {
            id,
            metadata,
            handler: Arc::new(TypedClosureNode::new(handler)),
        };
        self.registry.insert_node(registered)?;
        Ok(self)
    }

    /// Registers a typed handler returning `(S, RoutingDirective)` (for dynamic jumps or interrupts).
    pub fn add_directive_node<F, Fut>(
        &mut self,
        node_id: impl Into<String>,
        metadata: NodeMetadata,
        handler: F,
    ) -> WorkflowResult<&mut Self>
    where
        F: Fn(S, NodeExecutionRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = WorkflowResult<(S, RoutingDirective)>> + Send + 'static,
    {
        let id = NodeId::user(node_id)?;
        let registered = RegisteredNode {
            id,
            metadata,
            handler: Arc::new(TypedDirectiveClosureNode::new(handler)),
        };
        self.registry.insert_node(registered)?;
        Ok(self)
    }

    /// Registers a low-level channel patch handler `async fn(NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput>`.
    pub fn add_raw_node<F, Fut>(
        &mut self,
        node_id: impl Into<String>,
        metadata: NodeMetadata,
        handler: F,
    ) -> WorkflowResult<&mut Self>
    where
        F: Fn(NodeExecutionRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = WorkflowResult<NodeExecutionOutput>> + Send + 'static,
    {
        let id = NodeId::user(node_id)?;
        let registered = RegisteredNode {
            id,
            metadata,
            handler: Arc::new(RawClosureNode::new(handler)),
        };
        self.registry.insert_node(registered)?;
        Ok(self)
    }

    /// Registers a pre-boxed `RawNodeHandler` object (used by subgraphs, resilient wrappers, and DSL compilers).
    pub fn add_handler_node(
        &mut self,
        node_id: impl Into<String>,
        metadata: NodeMetadata,
        handler: Arc<dyn RawNodeHandler>,
    ) -> WorkflowResult<&mut Self> {
        let id = NodeId::user(node_id)?;
        self.registry.insert_node(RegisteredNode {
            id,
            metadata,
            handler,
        })?;
        Ok(self)
    }

    /// Adds a static directed edge `from -> to` (`"__start__"` and `"__end__"` allowed).
    pub fn add_edge(
        &mut self,
        from: impl Into<String>,
        to: impl Into<String>,
    ) -> WorkflowResult<&mut Self> {
        let src = NodeId::endpoint(from)?;
        let dst = NodeId::endpoint(to)?;
        self.registry.add_static_edge(StaticEdge::new(src, dst));
        Ok(self)
    }

    /// Shorthand for `add_edge("__start__", entry_node)`.
    pub fn add_entry_edge(&mut self, entry_node: impl Into<String>) -> WorkflowResult<&mut Self> {
        let dst = NodeId::user(entry_node)?;
        self.registry
            .add_static_edge(StaticEdge::new(NodeId::start(), dst));
        Ok(self)
    }

    /// Shorthand for `add_edge(exit_node, "__end__")`.
    pub fn add_finish_edge(&mut self, exit_node: impl Into<String>) -> WorkflowResult<&mut Self> {
        let src = NodeId::user(exit_node)?;
        self.registry
            .add_static_edge(StaticEdge::new(src, NodeId::end()));
        Ok(self)
    }

    /// Adds typed conditional routing edges evaluated after `source` completes.
    pub fn add_conditional_edges<F, R, I, K, V>(
        &mut self,
        source: impl Into<String>,
        router: F,
        branch_map: I,
    ) -> WorkflowResult<&mut Self>
    where
        F: Fn(&S) -> WorkflowResult<R> + Send + Sync + 'static,
        R: Into<RouteSelection> + Send + 'static,
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let src = NodeId::endpoint(source)?;
        let mut branches = BTreeMap::new();
        for (k, v) in branch_map {
            branches.insert(k.into(), NodeId::endpoint(v)?);
        }
        self.registry.add_conditional_group(ConditionalEdgeGroup {
            source: src,
            router: Arc::new(TypedSyncRouter::new(router)),
            branches,
            fallback_branch: None,
        });
        Ok(self)
    }

    /// Adds raw `GraphStateView`-based conditional routing edges.
    pub fn add_raw_conditional_edges<F, R, I, K, V>(
        &mut self,
        source: impl Into<String>,
        router: F,
        branch_map: I,
    ) -> WorkflowResult<&mut Self>
    where
        F: Fn(&GraphStateView) -> WorkflowResult<R> + Send + Sync + 'static,
        R: Into<RouteSelection> + Send + 'static,
        I: IntoIterator<Item = (K, V)>,
        K: Into<String>,
        V: Into<String>,
    {
        let src = NodeId::endpoint(source)?;
        let mut branches = BTreeMap::new();
        for (k, v) in branch_map {
            branches.insert(k.into(), NodeId::endpoint(v)?);
        }
        self.registry.add_conditional_group(ConditionalEdgeGroup {
            source: src,
            router: Arc::new(SyncViewRouter::new(router)),
            branches,
            fallback_branch: None,
        });
        Ok(self)
    }

    /// Adds a custom `ConditionalRouter` implementation with optional fallback branch.
    pub fn add_router_object(
        &mut self,
        source: impl Into<String>,
        router: Arc<dyn ConditionalRouter>,
        branches: BTreeMap<String, NodeId>,
        fallback_branch: Option<String>,
    ) -> WorkflowResult<&mut Self> {
        let src = NodeId::endpoint(source)?;
        self.registry.add_conditional_group(ConditionalEdgeGroup {
            source: src,
            router,
            branches,
            fallback_branch,
        });
        Ok(self)
    }

    /// Adds a multi-source join barrier edge waiting for all `sources` before scheduling `target`.
    pub fn add_barrier_edge<I, N>(
        &mut self,
        sources: I,
        target: impl Into<String>,
    ) -> WorkflowResult<&mut Self>
    where
        I: IntoIterator<Item = N>,
        N: Into<String>,
    {
        let mut src_set = BTreeSet::new();
        for s in sources {
            src_set.insert(NodeId::user(s)?);
        }
        let dst = NodeId::endpoint(target)?;
        let id = format!("barrier_{}_{}", dst.as_str(), self.barrier_seq);
        self.barrier_seq += 1;
        self.registry
            .add_barrier_edge(BarrierEdge::new(id, src_set, dst));
        Ok(self)
    }

    /// Runs full static topology validation and freezes an executable `CompiledGraph<S>`.
    pub fn compile(self) -> WorkflowResult<CompiledGraph<S>> {
        let topology = TopologyValidator::validate_and_analyze(
            &self.workflow_id,
            &self.registry,
            &self.channels,
            self.cycle_policy,
        )?;

        let mut static_out_edges: BTreeMap<NodeId, Vec<StaticEdge>> = BTreeMap::new();
        for edge in self.registry.static_edges() {
            static_out_edges
                .entry(edge.from.clone())
                .or_default()
                .push(edge.clone());
        }
        for list in static_out_edges.values_mut() {
            list.sort_by(|a, b| b.priority.cmp(&a.priority).then_with(|| a.to.cmp(&b.to)));
        }

        let mut conditional_out_edges: BTreeMap<NodeId, Vec<ConditionalEdgeGroup>> =
            BTreeMap::new();
        for group in self.registry.conditional_edges() {
            conditional_out_edges
                .entry(group.source.clone())
                .or_default()
                .push(group.clone());
        }

        let plan = Arc::new(CompiledGraphPlan {
            workflow_id: self.workflow_id,
            nodes: self.registry.nodes().clone(),
            static_out_edges,
            conditional_out_edges,
            barrier_edges: self.registry.barrier_edges().to_vec(),
            channel_prototype: self.channels,
            topology,
            cycle_policy: self.cycle_policy,
            default_budget: self.default_budget,
        });

        Ok(CompiledGraph {
            plan,
            _state_marker: PhantomData,
        })
    }
}

/// Validated, thread-safe executable workflow graph ready for concurrent Pregel runs.
#[derive(Clone)]
pub struct CompiledGraph<S: TypedState = Value> {
    plan: Arc<CompiledGraphPlan>,
    _state_marker: PhantomData<fn() -> S>,
}

impl<S: TypedState> std::fmt::Debug for CompiledGraph<S> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CompiledGraph")
            .field("workflow_id", &self.plan.workflow_id)
            .field("topology", &self.plan.topology)
            .finish()
    }
}

impl<S: TypedState> CompiledGraph<S> {
    pub fn workflow_id(&self) -> &WorkflowId {
        &self.plan.workflow_id
    }

    pub fn plan(&self) -> &Arc<CompiledGraphPlan> {
        &self.plan
    }

    pub fn topology(&self) -> &TopologyReport {
        &self.plan.topology
    }

    /// Executes the compiled graph to completion (or interrupt) using default execution settings.
    pub async fn run(&self, initial_state: S) -> WorkflowResult<WorkflowExecutionReport<S>> {
        self.run_with_config(initial_state, ExecutionConfig::default())
            .await
    }

    /// Executes the compiled graph with custom budgets, concurrency caps, cancel tokens, and observers.
    pub async fn run_with_config(
        &self,
        initial_state: S,
        config: ExecutionConfig,
    ) -> WorkflowResult<WorkflowExecutionReport<S>> {
        PregelRuntime::execute_fresh(&self.plan, initial_state, config).await
    }

    /// Resumes execution from a previously saved `WorkflowRunCheckpoint`.
    pub async fn resume_from_checkpoint(
        &self,
        checkpoint: WorkflowRunCheckpoint,
        config: ExecutionConfig,
    ) -> WorkflowResult<WorkflowExecutionReport<S>> {
        PregelRuntime::execute_from_checkpoint(&self.plan, checkpoint, config).await
    }

    /// Executes exactly one BSP superstep from `checkpoint` and returns the updated checkpoint & step trace.
    pub async fn step_once(
        &self,
        checkpoint: WorkflowRunCheckpoint,
        config: ExecutionConfig,
    ) -> WorkflowResult<SingleStepOutcome> {
        PregelRuntime::step_once(&self.plan, checkpoint, config).await
    }
}
