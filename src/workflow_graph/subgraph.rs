use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::workflow_graph::budget::ExecutionBudget;
use crate::workflow_graph::error::{ExecutionError, WorkflowError, WorkflowResult};
use crate::workflow_graph::graph::{CompiledGraph, StateGraph};
use crate::workflow_graph::observer::{ObserverChain, SuperstepObserver};
use crate::workflow_graph::pregel::{ExecutionConfig, WorkflowRunCheckpoint};
use crate::workflow_graph::registry::{
    NodeExecutionOutput, NodeExecutionRequest, RawNodeHandler, RoutingDirective,
};
use crate::workflow_graph::state_store::{GraphStateView, StateDiff};
use crate::workflow_graph::types::{
    ChannelKey, NodeExecutionMetric, NodeId, NodeMetadata, RunId, RunStatus, StatePatch,
    SuperstepIndex, SuperstepMetrics, TypedState, WorkflowId,
};

/// Metadata baggage key tracking current hierarchical subgraph call-stack depth.
pub const SUBGRAPH_DEPTH_META_KEY: &str = "__subgraph_nesting_depth";
/// Metadata baggage key holding optional resumed child checkpoint when continuing an interrupted subgraph.
pub const SUBGRAPH_RESUME_CHECKPOINT_KEY: &str = "__subgraph_resume_checkpoint";
/// Default maximum allowed nested subgraph depth to guard against recursive composition cycles.
pub const DEFAULT_MAX_SUBGRAPH_DEPTH: u64 = 8;

type CustomInputMapperFn =
    Arc<dyn Fn(&GraphStateView) -> WorkflowResult<BTreeMap<ChannelKey, Value>> + Send + Sync>;

type CustomOutputReducerFn = Arc<
    dyn Fn(&GraphStateView, &BTreeMap<ChannelKey, Value>) -> WorkflowResult<StatePatch>
        + Send
        + Sync,
>;

/// Declarative or custom projection transforming parent `GraphStateView` channels
/// into a nested child graph's initial channel map.
#[derive(Clone, Default)]
pub enum SubgraphInputMapping {
    /// Forward all available parent channels verbatim into the child graph.
    #[default]
    PassThroughAll,
    /// Forward only the listed subset of parent channels.
    SelectedChannels(BTreeSet<ChannelKey>),
    /// Rename parent channel keys `(parent_key -> child_key)` upon entry.
    RenameChannels(BTreeMap<ChannelKey, ChannelKey>),
    /// Arbitrary pure-Rust projection closure.
    Custom(CustomInputMapperFn),
}

impl std::fmt::Debug for SubgraphInputMapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::PassThroughAll => f.write_str("PassThroughAll"),
            Self::SelectedChannels(s) => f.debug_tuple("SelectedChannels").field(s).finish(),
            Self::RenameChannels(m) => f.debug_tuple("RenameChannels").field(m).finish(),
            Self::Custom(_) => f.write_str("Custom(<fn>)"),
        }
    }
}

impl SubgraphInputMapping {
    pub fn rename_pairs<I, P, C>(pairs: I) -> WorkflowResult<Self>
    where
        I: IntoIterator<Item = (P, C)>,
        P: Into<String>,
        C: Into<String>,
    {
        let mut map = BTreeMap::new();
        for (p, c) in pairs {
            map.insert(ChannelKey::new(p)?, ChannelKey::new(c)?);
        }
        Ok(Self::RenameChannels(map))
    }

    pub fn project(&self, parent_view: &GraphStateView) -> WorkflowResult<BTreeMap<ChannelKey, Value>> {
        match self {
            Self::PassThroughAll => Ok(parent_view.raw_channels().clone()),
            Self::SelectedChannels(allowed) => {
                let mut out = BTreeMap::new();
                for key in allowed {
                    if let Some(val) = parent_view.raw_channels().get(key) {
                        out.insert(key.clone(), val.clone());
                    }
                }
                Ok(out)
            }
            Self::RenameChannels(mapping) => {
                let mut out = BTreeMap::new();
                for (parent_key, child_key) in mapping {
                    if let Some(val) = parent_view.raw_channels().get(parent_key) {
                        out.insert(child_key.clone(), val.clone());
                    }
                }
                Ok(out)
            }
            Self::Custom(func) => func(parent_view),
        }
    }
}

/// Declarative or custom projection merging a completed child graph's final channels
/// back into a parent `StatePatch`.
#[derive(Clone, Default)]
pub enum SubgraphOutputMapping {
    /// Emit all child channels directly as updates to identically-named parent channels.
    #[default]
    MergeAllChannels,
    /// Emit only the listed subset of child channels back into the parent state.
    SelectedChannels(BTreeSet<ChannelKey>),
    /// Rename child channel keys `(child_key -> parent_key)` upon exit.
    RenameChannels(BTreeMap<ChannelKey, ChannelKey>),
    /// Encapsulate the entire child channel map as a JSON Object written to one `parent_channel`.
    NestUnderChannel(ChannelKey),
    /// Arbitrary pure-Rust reduction closure inspecting `(parent_view, child_channels)`.
    Custom(CustomOutputReducerFn),
}

impl std::fmt::Debug for SubgraphOutputMapping {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::MergeAllChannels => f.write_str("MergeAllChannels"),
            Self::SelectedChannels(s) => f.debug_tuple("SelectedChannels").field(s).finish(),
            Self::RenameChannels(m) => f.debug_tuple("RenameChannels").field(m).finish(),
            Self::NestUnderChannel(k) => f.debug_tuple("NestUnderChannel").field(k).finish(),
            Self::Custom(_) => f.write_str("Custom(<fn>)"),
        }
    }
}

impl SubgraphOutputMapping {
    pub fn rename_pairs<I, C, P>(pairs: I) -> WorkflowResult<Self>
    where
        I: IntoIterator<Item = (C, P)>,
        C: Into<String>,
        P: Into<String>,
    {
        let mut map = BTreeMap::new();
        for (c, p) in pairs {
            map.insert(ChannelKey::new(c)?, ChannelKey::new(p)?);
        }
        Ok(Self::RenameChannels(map))
    }

    pub fn extract_patch(
        &self,
        parent_view: &GraphStateView,
        child_channels: &BTreeMap<ChannelKey, Value>,
    ) -> WorkflowResult<StatePatch> {
        let mut patch = StatePatch::new();
        match self {
            Self::MergeAllChannels => {
                for (k, v) in child_channels {
                    if parent_view.raw_channels().get(k) != Some(v) {
                        patch.insert_raw(k.clone(), v.clone());
                    }
                }
            }
            Self::SelectedChannels(keys) => {
                for key in keys {
                    if let Some(v) = child_channels.get(key) {
                        patch.insert_raw(key.clone(), v.clone());
                    }
                }
            }
            Self::RenameChannels(mapping) => {
                for (child_key, parent_key) in mapping {
                    if let Some(v) = child_channels.get(child_key) {
                        patch.insert_raw(parent_key.clone(), v.clone());
                    }
                }
            }
            Self::NestUnderChannel(target_key) => {
                let mut obj = serde_json::Map::with_capacity(child_channels.len());
                for (k, v) in child_channels {
                    obj.insert(k.as_str().to_owned(), v.clone());
                }
                patch.insert_raw(target_key.clone(), Value::Object(obj));
            }
            Self::Custom(func) => {
                return func(parent_view, child_channels);
            }
        }
        Ok(patch)
    }
}

/// Envelope stored inside a parent `PendingInterrupt::payload` when an embedded
/// child subgraph triggers a human-in-the-loop interrupt breakpoint.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct NestedSubgraphInterruptEnvelope {
    pub parent_node_id: NodeId,
    pub child_workflow_id: WorkflowId,
    pub child_interrupt_id: String,
    pub child_node_id: NodeId,
    pub child_prompt: String,
    pub child_payload: Value,
    pub child_checkpoint: WorkflowRunCheckpoint,
}

/// Observer adapter forwarding child superstep lifecycle events into a shared observer chain
/// with hierarchical `parent_node:child_node` node identifiers.
pub struct NamespacedSubgraphObserver {
    namespace_prefix: String,
    downstream: ObserverChain,
}

impl NamespacedSubgraphObserver {
    pub fn new(namespace_prefix: impl Into<String>, downstream: ObserverChain) -> Self {
        Self {
            namespace_prefix: namespace_prefix.into(),
            downstream,
        }
    }

    fn qualify(&self, child_node: &NodeId) -> NodeId {
        let qualified = format!("{}:{}", self.namespace_prefix, child_node.as_str());
        NodeId::user(qualified).unwrap_or_else(|_| child_node.clone())
    }
}

#[async_trait]
impl SuperstepObserver for NamespacedSubgraphObserver {
    async fn on_node_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        attempt: u32,
    ) -> WorkflowResult<()> {
        let qualified = self.qualify(node_id);
        self.downstream
            .emit_node_started(run_id, superstep, &qualified, attempt)
            .await
    }

    async fn on_node_completed(
        &self,
        run_id: &RunId,
        metric: &NodeExecutionMetric,
    ) -> WorkflowResult<()> {
        let mut cloned = metric.clone();
        cloned.node_id = self.qualify(&metric.node_id);
        self.downstream.emit_node_completed(run_id, &cloned).await
    }

    async fn on_superstep_committed(
        &self,
        run_id: &RunId,
        metrics: &SuperstepMetrics,
        diff: &StateDiff,
        post_commit_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        let mut qualified_metrics = metrics.clone();
        qualified_metrics.active_nodes = metrics
            .active_nodes
            .iter()
            .map(|n| self.qualify(n))
            .collect();
        qualified_metrics.next_frontier = metrics
            .next_frontier
            .iter()
            .map(|n| self.qualify(n))
            .collect();
        self.downstream
            .emit_superstep_committed(run_id, &qualified_metrics, diff, post_commit_view)
            .await
    }
}

/// Composable vertex adapter embedding any `CompiledGraph<ChildS>` inside a parent `StateGraph`.
pub struct SubgraphNode<ChildS: TypedState = Value> {
    child_graph: CompiledGraph<ChildS>,
    base_child_state: Option<ChildS>,
    input_mapping: SubgraphInputMapping,
    output_mapping: SubgraphOutputMapping,
    budget_override: Option<ExecutionBudget>,
    child_observers: ObserverChain,
    max_nesting_depth: u64,
}

impl<ChildS: TypedState> SubgraphNode<ChildS> {
    pub fn new(child_graph: CompiledGraph<ChildS>) -> Self {
        Self {
            child_graph,
            base_child_state: None,
            input_mapping: SubgraphInputMapping::PassThroughAll,
            output_mapping: SubgraphOutputMapping::MergeAllChannels,
            budget_override: None,
            child_observers: ObserverChain::new(),
            max_nesting_depth: DEFAULT_MAX_SUBGRAPH_DEPTH,
        }
    }

    /// Seeds unmapped child struct fields from `base` before overlaying `input_mapping` channels.
    pub fn with_base_child_state(mut self, base: ChildS) -> Self {
        self.base_child_state = Some(base);
        self
    }

    pub fn with_input_mapping(mut self, mapping: SubgraphInputMapping) -> Self {
        self.input_mapping = mapping;
        self
    }

    pub fn with_output_mapping(mut self, mapping: SubgraphOutputMapping) -> Self {
        self.output_mapping = mapping;
        self
    }

    pub fn with_budget(mut self, budget: ExecutionBudget) -> Self {
        self.budget_override = Some(budget);
        self
    }

    pub fn with_forwarded_observer(mut self, observer: Arc<dyn SuperstepObserver>) -> Self {
        self.child_observers.push(observer);
        self
    }

    pub fn with_max_nesting_depth(mut self, max_depth: u64) -> Self {
        self.max_nesting_depth = max_depth.max(1);
        self
    }

    pub fn child_graph(&self) -> &CompiledGraph<ChildS> {
        &self.child_graph
    }
}

#[async_trait]
impl<ChildS: TypedState> RawNodeHandler for SubgraphNode<ChildS> {
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        let current_depth = request
            .metadata
            .get(SUBGRAPH_DEPTH_META_KEY)
            .and_then(Value::as_u64)
            .unwrap_or(0);
        let next_depth = current_depth.saturating_add(1);
        if next_depth > self.max_nesting_depth {
            return Err(WorkflowError::execution(ExecutionError::NodeFailed {
                node_id: request.node_id.as_str().to_owned(),
                superstep: request.superstep.as_u64(),
                retryable: false,
                message: format!(
                    "nested subgraph call depth {next_depth} exceeds max_nesting_depth {}",
                    self.max_nesting_depth
                ),
            }));
        }

        let mut child_budget = self
            .budget_override
            .clone()
            .unwrap_or_else(|| self.child_graph.plan().default_budget.clone());
        if let Some(parent_rem) = request.effective_timeout {
            child_budget.workflow_timeout = match child_budget.workflow_timeout {
                Some(existing) => Some(existing.min(parent_rem)),
                None => Some(parent_rem),
            };
        }

        let child_run_id = RunId::new(format!(
            "{}_sub_{}_s{}",
            request.run_id.as_str(),
            request.node_id.as_str(),
            request.superstep.as_u64()
        ))
        .unwrap_or_else(|_| RunId::generate());

        let mut child_meta = (*request.metadata).clone();
        child_meta.insert(SUBGRAPH_DEPTH_META_KEY.to_owned(), Value::from(next_depth));

        let mut child_config = ExecutionConfig::default()
            .with_run_id(child_run_id)
            .with_budget(child_budget)
            .with_cancel_token(request.cancel_token.child_token());
        child_config.metadata = Arc::new(child_meta);

        if !self.child_observers.is_empty() {
            let namespaced = Arc::new(NamespacedSubgraphObserver::new(
                request.node_id.as_str(),
                self.child_observers.clone(),
            ));
            child_config = child_config.with_observer(namespaced);
        }

        // Check if metadata carries a resumed child checkpoint for this exact parent node.
        let resume_key = format!("{SUBGRAPH_RESUME_CHECKPOINT_KEY}:{}", request.node_id);
        let child_report = if let Some(saved_ckpt_val) = request.metadata.get(&resume_key) {
            let child_ckpt: WorkflowRunCheckpoint = serde_json::from_value(saved_ckpt_val.clone())?;
            self.child_graph
                .resume_from_checkpoint(child_ckpt, child_config)
                .await?
        } else {
            let mut seed_channels = match &self.base_child_state {
                Some(base) => base.to_channel_map()?,
                None => BTreeMap::new(),
            };
            for (k, v) in self.input_mapping.project(&request.state_view)? {
                seed_channels.insert(k, v);
            }
            let child_initial = ChildS::from_channel_map(&seed_channels)?;
            self.child_graph
                .run_with_config(child_initial, child_config)
                .await?
        };

        let patch = self
            .output_mapping
            .extract_patch(&request.state_view, &child_report.raw_channels)?;

        let mut output = NodeExecutionOutput::from_patch(patch)
            .with_tokens(child_report.budget_usage.tokens_consumed)
            .with_cost_micros(child_report.budget_usage.cost_micros_consumed)
            .with_artifact(
                "subgraph_supersteps",
                Value::from(child_report.supersteps.len() as u64),
            );

        if child_report.status == RunStatus::Interrupted
            && let Some(child_intr) = child_report.checkpoint.pending_interrupt.clone()
        {
            let qualified_intr_id = format!(
                "{}::{}",
                request.node_id.as_str(),
                child_intr.interrupt_id
            );
            let envelope = NestedSubgraphInterruptEnvelope {
                parent_node_id: request.node_id.clone(),
                child_workflow_id: child_report.workflow_id,
                child_interrupt_id: child_intr.interrupt_id,
                child_node_id: child_intr.node_id,
                child_prompt: child_intr.prompt.clone(),
                child_payload: child_intr.payload,
                child_checkpoint: child_report.checkpoint,
            };
            output.directive = RoutingDirective::RequestInterrupt {
                interrupt_id: qualified_intr_id,
                prompt: format!("[subgraph {}] {}", request.node_id, child_intr.prompt),
                payload: serde_json::to_value(envelope)?,
            };
        }

        Ok(output)
    }
}

impl<ParentS: TypedState> StateGraph<ParentS> {
    /// Registers an embedded `CompiledGraph<ChildS>` as a single vertex in `self`.
    pub fn add_subgraph<ChildS: TypedState>(
        &mut self,
        node_id: impl Into<String>,
        metadata: NodeMetadata,
        subgraph: SubgraphNode<ChildS>,
    ) -> WorkflowResult<&mut Self> {
        self.add_handler_node(node_id, metadata, Arc::new(subgraph))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::observer::InMemoryTraceObserver;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct OuterState {
        raw_topic: String,
        refined_draft: String,
        published: bool,
    }

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    #[serde(default)]
    struct InnerDraftState {
        topic: String,
        revisions: u32,
        draft: String,
    }

    #[tokio::test]
    async fn nested_cyclic_subgraph_executes_and_maps_channels_with_token_propagation() {
        // Build inner cyclic drafter/critic subgraph
        let mut inner = StateGraph::<InnerDraftState>::new("inner_refiner").unwrap();
        inner
            .add_raw_node("draft_step", NodeMetadata::default(), |req| async move {
                let mut st: InnerDraftState = req.project_state()?;
                st.revisions += 1;
                st.draft = format!("v{}:{}", st.revisions, st.topic);
                let before: InnerDraftState = req.project_state()?;
                Ok(NodeExecutionOutput::from_typed_transition(&before, &st)?.with_tokens(50))
            })
            .unwrap()
            .add_entry_edge("draft_step")
            .unwrap()
            .add_conditional_edges(
                "draft_step",
                |st: &InnerDraftState| {
                    if st.revisions >= 3 {
                        Ok("done")
                    } else {
                        Ok("revise")
                    }
                },
                [("revise", "draft_step"), ("done", "__end__")],
            )
            .unwrap();
        let compiled_inner = inner.compile().unwrap();

        let shared_trace = Arc::new(InMemoryTraceObserver::new());
        let sub_node = SubgraphNode::new(compiled_inner)
            .with_input_mapping(
                SubgraphInputMapping::rename_pairs([("raw_topic", "topic")]).unwrap(),
            )
            .with_output_mapping(
                SubgraphOutputMapping::rename_pairs([("draft", "refined_draft")]).unwrap(),
            )
            .with_forwarded_observer(shared_trace.clone());

        let mut outer = StateGraph::<OuterState>::new("outer_publisher").unwrap();
        outer
            .add_subgraph("refine_subgraph", NodeMetadata::default(), sub_node)
            .unwrap()
            .add_node("publish", |mut st, _req| async move {
                st.published = !st.refined_draft.is_empty();
                Ok(st)
            })
            .unwrap()
            .add_entry_edge("refine_subgraph")
            .unwrap()
            .add_edge("refine_subgraph", "publish")
            .unwrap()
            .add_finish_edge("publish")
            .unwrap();

        let compiled_outer = outer.compile().unwrap();
        let report = compiled_outer
            .run(OuterState {
                raw_topic: "distributed-pregel".to_owned(),
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(report.status, RunStatus::Completed);
        assert!(report.final_state.published);
        assert_eq!(report.final_state.refined_draft, "v3:distributed-pregel");
        // 3 inner cyclic revisions * 50 tokens each = 150 tokens propagated to parent budget!
        assert_eq!(report.budget_usage.tokens_consumed, 150);
        // Namespaced observer recorded `refine_subgraph:draft_step` events!
        assert!(shared_trace.snapshot_events().len() >= 6);
    }
}
