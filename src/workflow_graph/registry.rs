use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::workflow_graph::error::{ExecutionError, TopologyError, WorkflowResult};
use crate::workflow_graph::state_store::GraphStateView;
use crate::workflow_graph::types::{
    NodeId, NodeMetadata, RunId, StatePatch, SuperstepIndex, TypedState, WorkflowId,
};

/// Context packet supplied to a node handler when invoked during a Pregel superstep.
#[derive(Debug, Clone)]
pub struct NodeExecutionRequest {
    pub workflow_id: WorkflowId,
    pub run_id: RunId,
    pub node_id: NodeId,
    pub superstep: SuperstepIndex,
    pub attempt: u32,
    pub state_view: GraphStateView,
    pub cancel_token: CancellationToken,
    pub effective_timeout: Option<Duration>,
    pub metadata: Arc<BTreeMap<String, Value>>,
}

impl NodeExecutionRequest {
    pub fn is_cancelled(&self) -> bool {
        self.cancel_token.is_cancelled()
    }

    /// Projects the immutable superstep state snapshot into strongly-typed `S`.
    pub fn project_state<S: TypedState>(&self) -> WorkflowResult<S> {
        self.state_view.project::<S>()
    }
}

/// Dynamic control-flow directive optionally returned alongside a node's `StatePatch`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum RoutingDirective {
    /// Standard Pregel/LangGraph behavior: evaluate outgoing static, conditional, and barrier edges.
    #[default]
    FollowGraphEdges,
    /// Override static outgoing edges and explicitly schedule `targets` in the next superstep.
    JumpTo(Vec<NodeId>),
    /// Immediately converge the run cleanly as if transitioning directly to `__end__`.
    TerminateRun,
    /// Halt execution at a durable human-in-the-loop breakpoint awaiting external approval/resume.
    RequestInterrupt {
        interrupt_id: String,
        prompt: String,
        payload: Value,
    },
}

/// Result payload emitted by a completed node execution.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct NodeExecutionOutput {
    pub patch: StatePatch,
    pub directive: RoutingDirective,
    pub tokens_consumed: u64,
    pub cost_micros_consumed: u64,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub artifacts: BTreeMap<String, Value>,
}

impl NodeExecutionOutput {
    pub fn empty() -> Self {
        Self::default()
    }

    pub fn from_patch(patch: StatePatch) -> Self {
        Self {
            patch,
            ..Self::default()
        }
    }

    /// Builds a `NodeExecutionOutput` by diffing `before` and `after` typed states.
    pub fn from_typed_transition<S: TypedState>(before: &S, after: &S) -> WorkflowResult<Self> {
        let patch = S::diff_patch(before, after)?;
        Ok(Self::from_patch(patch))
    }

    pub fn with_directive(mut self, directive: RoutingDirective) -> Self {
        self.directive = directive;
        self
    }

    pub fn with_jump_to(mut self, targets: Vec<NodeId>) -> Self {
        self.directive = RoutingDirective::JumpTo(targets);
        self
    }

    pub fn with_interrupt(
        mut self,
        interrupt_id: impl Into<String>,
        prompt: impl Into<String>,
        payload: Value,
    ) -> Self {
        self.directive = RoutingDirective::RequestInterrupt {
            interrupt_id: interrupt_id.into(),
            prompt: prompt.into(),
            payload,
        };
        self
    }

    pub fn with_tokens(mut self, tokens: u64) -> Self {
        self.tokens_consumed = tokens;
        self
    }

    pub fn with_cost_micros(mut self, micros: u64) -> Self {
        self.cost_micros_consumed = micros;
        self
    }

    pub fn with_artifact(mut self, key: impl Into<String>, value: Value) -> Self {
        self.artifacts.insert(key.into(), value);
        self
    }
}

/// Erased async handler interface executed by the Pregel BSP superstep engine.
#[async_trait]
pub trait RawNodeHandler: Send + Sync {
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput>;
}

type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Async closure adapter operating directly on `NodeExecutionRequest` -> `NodeExecutionOutput`.
pub struct RawClosureNode<F> {
    func: F,
}

impl<F> RawClosureNode<F> {
    pub fn new(func: F) -> Self {
        Self { func }
    }
}

#[async_trait]
impl<F, Fut> RawNodeHandler for RawClosureNode<F>
where
    F: Fn(NodeExecutionRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = WorkflowResult<NodeExecutionOutput>> + Send + 'static,
{
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        (self.func)(request).await
    }
}

/// Ergonomic typed async closure adapter `async fn(S, NodeExecutionRequest) -> WorkflowResult<S>`.
/// Automatically projects `S` from the read-only superstep view and emits a minimal `StatePatch`
/// containing only fields modified by the node!
pub struct TypedClosureNode<S, F> {
    func: F,
    _marker: PhantomData<fn() -> S>,
}

impl<S, F> TypedClosureNode<S, F> {
    pub fn new(func: F) -> Self {
        Self {
            func,
            _marker: PhantomData,
        }
    }
}

#[async_trait]
impl<S, F, Fut> RawNodeHandler for TypedClosureNode<S, F>
where
    S: TypedState,
    F: Fn(S, NodeExecutionRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = WorkflowResult<S>> + Send + 'static,
{
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        let before = request.project_state::<S>()?;
        let after = (self.func)(before.clone(), request).await?;
        NodeExecutionOutput::from_typed_transition(&before, &after)
    }
}

/// Typed async closure adapter allowing a typed handler to return both updated state `S`
/// and a `RoutingDirective` (e.g., `JumpTo`, `TerminateRun`, or `RequestInterrupt`).
pub struct TypedDirectiveClosureNode<S, F> {
    func: F,
    _marker: PhantomData<fn() -> S>,
}

impl<S, F> TypedDirectiveClosureNode<S, F> {
    pub fn new(func: F) -> Self {
        Self {
            func,
            _marker: PhantomData,
        }
    }
}

#[async_trait]
impl<S, F, Fut> RawNodeHandler for TypedDirectiveClosureNode<S, F>
where
    S: TypedState,
    F: Fn(S, NodeExecutionRequest) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = WorkflowResult<(S, RoutingDirective)>> + Send + 'static,
{
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        let before = request.project_state::<S>()?;
        let (after, directive) = (self.func)(before.clone(), request).await?;
        let out = NodeExecutionOutput::from_typed_transition(&before, &after)?;
        Ok(out.with_directive(directive))
    }
}

/// Registered vertex inside a `StateGraph`.
#[derive(Clone)]
pub struct RegisteredNode {
    pub id: NodeId,
    pub metadata: NodeMetadata,
    pub handler: Arc<dyn RawNodeHandler>,
}

impl fmt::Debug for RegisteredNode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegisteredNode")
            .field("id", &self.id)
            .field("metadata", &self.metadata)
            .finish_non_exhaustive()
    }
}

/// Unconditional directed edge `from -> to`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StaticEdge {
    pub from: NodeId,
    pub to: NodeId,
    pub label: Option<String>,
    pub priority: i32,
}

impl StaticEdge {
    pub fn new(from: NodeId, to: NodeId) -> Self {
        Self {
            from,
            to,
            label: None,
            priority: 0,
        }
    }

    pub fn with_label(mut self, label: impl Into<String>) -> Self {
        self.label = Some(label.into());
        self
    }

    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }
}

/// Branch selection emitted by a conditional router after inspecting superstep state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RouteSelection {
    /// Activate a single named branch key in `ConditionalEdgeGroup::branches`.
    Single(String),
    /// Fan-out concurrently to multiple named branch keys in the next superstep.
    FanOut(Vec<String>),
}

impl From<String> for RouteSelection {
    fn from(s: String) -> Self {
        Self::Single(s)
    }
}

impl From<&str> for RouteSelection {
    fn from(s: &str) -> Self {
        Self::Single(s.to_owned())
    }
}

impl From<Vec<String>> for RouteSelection {
    fn from(v: Vec<String>) -> Self {
        Self::FanOut(v)
    }
}

/// Evaluates state at the end of `source` node execution to choose downstream branch keys.
pub trait ConditionalRouter: Send + Sync {
    fn select_branches<'a>(
        &'a self,
        state: &'a GraphStateView,
    ) -> BoxFuture<'a, WorkflowResult<RouteSelection>>;
}

/// Closure wrapper for synchronous state-view routers.
pub struct SyncViewRouter<F> {
    func: F,
}

impl<F> SyncViewRouter<F> {
    pub fn new(func: F) -> Self {
        Self { func }
    }
}

impl<F, R> ConditionalRouter for SyncViewRouter<F>
where
    F: Fn(&GraphStateView) -> WorkflowResult<R> + Send + Sync + 'static,
    R: Into<RouteSelection> + Send + 'static,
{
    fn select_branches<'a>(
        &'a self,
        state: &'a GraphStateView,
    ) -> BoxFuture<'a, WorkflowResult<RouteSelection>> {
        let res = (self.func)(state).map(Into::into);
        Box::pin(async move { res })
    }
}

/// Closure wrapper for strongly-typed state routers `Fn(&S) -> WorkflowResult<R>`.
pub struct TypedSyncRouter<S, F> {
    func: F,
    _marker: PhantomData<fn() -> S>,
}

impl<S, F> TypedSyncRouter<S, F> {
    pub fn new(func: F) -> Self {
        Self {
            func,
            _marker: PhantomData,
        }
    }
}

impl<S, F, R> ConditionalRouter for TypedSyncRouter<S, F>
where
    S: TypedState,
    F: Fn(&S) -> WorkflowResult<R> + Send + Sync + 'static,
    R: Into<RouteSelection> + Send + 'static,
{
    fn select_branches<'a>(
        &'a self,
        state: &'a GraphStateView,
    ) -> BoxFuture<'a, WorkflowResult<RouteSelection>> {
        let projected = state.project::<S>();
        let res = projected.and_then(|typed| (self.func)(&typed).map(Into::into));
        Box::pin(async move { res })
    }
}

/// Conditional multi-branch edge definition attached to `source`.
#[derive(Clone)]
pub struct ConditionalEdgeGroup {
    pub source: NodeId,
    pub router: Arc<dyn ConditionalRouter>,
    pub branches: BTreeMap<String, NodeId>,
    pub fallback_branch: Option<String>,
}

impl fmt::Debug for ConditionalEdgeGroup {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ConditionalEdgeGroup")
            .field("source", &self.source)
            .field("branches", &self.branches)
            .field("fallback_branch", &self.fallback_branch)
            .finish_non_exhaustive()
    }
}

impl ConditionalEdgeGroup {
    /// Evaluates the router against `state` and resolves branch keys to target `NodeId`s.
    pub async fn resolve_targets(&self, state: &GraphStateView) -> WorkflowResult<Vec<NodeId>> {
        let selection = self.router.select_branches(state).await.map_err(|err| {
            ExecutionError::RouterEvaluationFailed {
                source_node: self.source.as_str().to_owned(),
                message: err.to_string(),
            }
        })?;

        let keys = match selection {
            RouteSelection::Single(k) => vec![k],
            RouteSelection::FanOut(ks) => ks,
        };

        let mut resolved = Vec::with_capacity(keys.len());
        for key in keys {
            if let Some(target) = self.branches.get(&key) {
                resolved.push(target.clone());
            } else if let Some(fb) = &self.fallback_branch
                && let Some(target) = self.branches.get(fb)
            {
                resolved.push(target.clone());
            } else {
                return Err(ExecutionError::InvalidRouteBranch {
                    source_node: self.source.as_str().to_owned(),
                    branch_key: key,
                    valid_keys: self.branches.keys().cloned().collect(),
                }
                .into());
            }
        }
        Ok(resolved)
    }
}

/// Multi-source synchronization barrier edge (`all(sources) -> target`).
/// `target` is scheduled only after every node in `sources` has completed since the last firing.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BarrierEdge {
    pub barrier_id: String,
    pub sources: BTreeSet<NodeId>,
    pub target: NodeId,
}

impl BarrierEdge {
    pub fn new(
        barrier_id: impl Into<String>,
        sources: BTreeSet<NodeId>,
        target: NodeId,
    ) -> Self {
        Self {
            barrier_id: barrier_id.into(),
            sources,
            target,
        }
    }
}

/// Mutable registration table accumulating vertices and edges prior to `StateGraph::compile()`.
#[derive(Debug, Clone, Default)]
pub struct NodeEdgeRegistry {
    nodes: BTreeMap<NodeId, RegisteredNode>,
    static_edges: Vec<StaticEdge>,
    conditional_edges: Vec<ConditionalEdgeGroup>,
    barrier_edges: Vec<BarrierEdge>,
}

impl NodeEdgeRegistry {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_node(&mut self, node: RegisteredNode) -> WorkflowResult<()> {
        if node.id.is_sentinel() {
            return Err(TopologyError::ReservedNodeId {
                node_id: node.id.as_str().to_owned(),
            }
            .into());
        }
        if self.nodes.contains_key(&node.id) {
            return Err(TopologyError::DuplicateNode {
                node_id: node.id.as_str().to_owned(),
            }
            .into());
        }
        self.nodes.insert(node.id.clone(), node);
        Ok(())
    }

    pub fn add_static_edge(&mut self, edge: StaticEdge) {
        if !self
            .static_edges
            .iter()
            .any(|e| e.from == edge.from && e.to == edge.to)
        {
            self.static_edges.push(edge);
        }
    }

    pub fn add_conditional_group(&mut self, group: ConditionalEdgeGroup) {
        self.conditional_edges.push(group);
    }

    pub fn add_barrier_edge(&mut self, barrier: BarrierEdge) {
        self.barrier_edges.push(barrier);
    }

    pub fn nodes(&self) -> &BTreeMap<NodeId, RegisteredNode> {
        &self.nodes
    }

    pub fn get_node(&self, id: &NodeId) -> Option<&RegisteredNode> {
        self.nodes.get(id)
    }

    pub fn static_edges(&self) -> &[StaticEdge] {
        &self.static_edges
    }

    pub fn conditional_edges(&self) -> &[ConditionalEdgeGroup] {
        &self.conditional_edges
    }

    pub fn barrier_edges(&self) -> &[BarrierEdge] {
        &self.barrier_edges
    }

    /// Checks whether `id` is either a sentinel (`__start__`, `__end__`) or a registered user node.
    pub fn is_valid_endpoint(&self, id: &NodeId) -> bool {
        id.is_sentinel() || self.nodes.contains_key(id)
    }

    /// Enumerates all statically declared outgoing neighbors of `node` (union of static,
    /// conditional branch targets, and barrier targets).
    pub fn all_declared_successors(&self, node: &NodeId) -> BTreeSet<NodeId> {
        let mut out = BTreeSet::new();
        for edge in &self.static_edges {
            if &edge.from == node {
                out.insert(edge.to.clone());
            }
        }
        for group in &self.conditional_edges {
            if &group.source == node {
                for target in group.branches.values() {
                    out.insert(target.clone());
                }
            }
        }
        for barrier in &self.barrier_edges {
            if barrier.sources.contains(node) {
                out.insert(barrier.target.clone());
            }
        }
        out
    }
}
