use std::collections::BTreeMap;
use std::future::Future;
use std::marker::PhantomData;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::workflow_graph::budget::ExecutionBudget;
use crate::workflow_graph::error::{BudgetError, ExecutionError, WorkflowError, WorkflowResult};
use crate::workflow_graph::graph::{CompiledGraph, StateGraph};
use crate::workflow_graph::pregel::ExecutionConfig;
use crate::workflow_graph::registry::{
    NodeExecutionOutput, NodeExecutionRequest, RawNodeHandler,
};
use crate::workflow_graph::state_store::GraphStateView;
use crate::workflow_graph::types::{NodeMetadata, RunId, TypedState};

/// Dynamic runtime `Send` packet dispatching an isolated work shard during map-reduce fan-out.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SendPacket<T = Value> {
    pub shard_index: usize,
    pub shard_id: String,
    pub payload: T,
    pub priority: i32,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub attributes: BTreeMap<String, Value>,
}

impl<T> SendPacket<T> {
    pub fn new(shard_index: usize, shard_id: impl Into<String>, payload: T) -> Self {
        Self {
            shard_index,
            shard_id: shard_id.into(),
            payload,
            priority: 0,
            attributes: BTreeMap::new(),
        }
    }

    pub fn with_priority(mut self, priority: i32) -> Self {
        self.priority = priority;
        self
    }

    pub fn with_attribute(mut self, key: impl Into<String>, value: Value) -> Self {
        self.attributes.insert(key.into(), value);
        self
    }
}

/// Quorum tolerance rule evaluated during the map-reduce fan-in barrier join.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FanInQuorumPolicy {
    /// Every dynamically emitted shard must succeed; first failure cancels remaining shards.
    #[default]
    RequireAll,
    /// Succeed if at least `min_succeeded` shards complete without error.
    MinimumCount { min_succeeded: usize },
    /// Succeed if `(succeeded * 100 / total) >= min_percent` (1..=100).
    MinimumPercent { min_percent: u8 },
    /// Proceed to the reducer even if all shards fail (passing whatever succeeded).
    BestEffort,
}

impl FanInQuorumPolicy {
    pub fn is_satisfied(self, total_shards: usize, succeeded_shards: usize) -> bool {
        if total_shards == 0 {
            return true;
        }
        match self {
            Self::RequireAll => succeeded_shards == total_shards,
            Self::MinimumCount { min_succeeded } => {
                succeeded_shards >= min_succeeded.min(total_shards)
            }
            Self::MinimumPercent { min_percent } => {
                let pct = usize::from(min_percent.clamp(1, 100));
                succeeded_shards.saturating_mul(100) >= total_shards.saturating_mul(pct)
            }
            Self::BestEffort => true,
        }
    }

    pub fn fail_fast_on_first_error(self) -> bool {
        matches!(self, Self::RequireAll)
    }
}

/// Execution context supplied to each concurrent map shard worker.
#[derive(Debug, Clone)]
pub struct ShardWorkerContext {
    pub parent_run_id: RunId,
    pub shard_index: usize,
    pub shard_id: String,
    pub cancel_token: CancellationToken,
    pub state_view: GraphStateView,
}

/// Output envelope returned by a single map shard worker.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShardWorkerOutput<R> {
    pub value: R,
    pub tokens_consumed: u64,
    pub cost_micros_consumed: u64,
}

impl<R> ShardWorkerOutput<R> {
    pub fn new(value: R) -> Self {
        Self {
            value,
            tokens_consumed: 0,
            cost_micros_consumed: 0,
        }
    }

    pub fn with_tokens(mut self, tokens: u64) -> Self {
        self.tokens_consumed = tokens;
        self
    }

    pub fn with_cost_micros(mut self, micros: u64) -> Self {
        self.cost_micros_consumed = micros;
        self
    }
}

/// Per-shard telemetry record collected at the fan-in join boundary.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ShardTelemetry {
    pub shard_index: usize,
    pub shard_id: String,
    pub succeeded: bool,
    pub duration_ms: u64,
    pub tokens_consumed: u64,
    pub cost_micros_consumed: u64,
    pub error: Option<String>,
}

/// Consolidated fan-in telemetry summary passed to the reducer and attached as node artifact.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MapReduceSummary {
    pub total_shards: usize,
    pub succeeded_shards: usize,
    pub failed_shards: usize,
    pub wall_time_ms: u64,
    pub max_shard_duration_ms: u64,
    pub total_tokens: u64,
    pub total_cost_micros: u64,
    pub shards: Vec<ShardTelemetry>,
}

/// Completed shard tuple `(shard_index, shard_id, output_value)` delivered in deterministic
/// `shard_index` ascending order to the fan-in reducer.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompletedShard<R> {
    pub shard_index: usize,
    pub shard_id: String,
    pub value: R,
}

type BoxShardFuture<'a, R> =
    Pin<Box<dyn Future<Output = WorkflowResult<ShardWorkerOutput<R>>> + Send + 'a>>;

/// Asynchronous shard worker trait supporting both pure async closures and full child `CompiledGraph`s.
pub trait ShardMapper<Item, ResultItem>: Send + Sync {
    fn map_shard<'a>(
        &'a self,
        item: Item,
        ctx: ShardWorkerContext,
    ) -> BoxShardFuture<'a, ResultItem>;
}

/// Ergonomic closure adapter implementing `ShardMapper`.
pub struct ClosureShardMapper<F> {
    func: F,
}

impl<F> ClosureShardMapper<F> {
    pub fn new(func: F) -> Self {
        Self { func }
    }
}

impl<Item, ResultItem, F, Fut> ShardMapper<Item, ResultItem> for ClosureShardMapper<F>
where
    Item: Send + 'static,
    ResultItem: Send + 'static,
    F: Fn(Item, ShardWorkerContext) -> Fut + Send + Sync + 'static,
    Fut: Future<Output = WorkflowResult<ShardWorkerOutput<ResultItem>>> + Send + 'static,
{
    fn map_shard<'a>(
        &'a self,
        item: Item,
        ctx: ShardWorkerContext,
    ) -> BoxShardFuture<'a, ResultItem> {
        Box::pin((self.func)(item, ctx))
    }
}

/// `ShardMapper` executing a full `CompiledGraph<ShardState>` independently for every dynamic `SendPacket`!
pub struct SubgraphShardMapper<ShardState: TypedState> {
    worker_graph: CompiledGraph<ShardState>,
    shard_budget: Option<ExecutionBudget>,
}

impl<ShardState: TypedState> SubgraphShardMapper<ShardState> {
    pub fn new(worker_graph: CompiledGraph<ShardState>) -> Self {
        Self {
            worker_graph,
            shard_budget: None,
        }
    }

    pub fn with_shard_budget(mut self, budget: ExecutionBudget) -> Self {
        self.shard_budget = Some(budget);
        self
    }
}

impl<ShardState: TypedState> ShardMapper<ShardState, ShardState>
    for SubgraphShardMapper<ShardState>
{
    fn map_shard<'a>(
        &'a self,
        item: ShardState,
        ctx: ShardWorkerContext,
    ) -> BoxShardFuture<'a, ShardState> {
        let graph = self.worker_graph.clone();
        let budget_opt = self.shard_budget.clone();
        Box::pin(async move {
            let shard_run_id = RunId::new(format!(
                "{}_map_{}",
                ctx.parent_run_id.as_str(),
                ctx.shard_index
            ))
            .unwrap_or_else(|_| RunId::generate());

            let mut cfg = ExecutionConfig::default()
                .with_run_id(shard_run_id)
                .with_cancel_token(ctx.cancel_token);
            if let Some(b) = budget_opt {
                cfg = cfg.with_budget(b);
            }
            let report = graph.run_with_config(item, cfg).await?;
            Ok(ShardWorkerOutput {
                value: report.final_state,
                tokens_consumed: report.budget_usage.tokens_consumed,
                cost_micros_consumed: report.budget_usage.cost_micros_consumed,
            })
        })
    }
}

type SplitterFn<S, Item> =
    Arc<dyn Fn(&S, &GraphStateView) -> WorkflowResult<Vec<SendPacket<Item>>> + Send + Sync>;

type FanInReducerFn<S, ResultItem> = Arc<
    dyn Fn(S, Vec<CompletedShard<ResultItem>>, &MapReduceSummary) -> WorkflowResult<S>
        + Send
        + Sync,
>;

/// Dynamic `Send` Map-Reduce node handler executing runtime-determined `0..N` parallel shards
/// and deterministically joining results back into parent typed state `S`.
pub struct DynamicMapReduceNode<S, Item, ResultItem>
where
    S: TypedState,
    Item: Send + Sync + 'static,
    ResultItem: Send + Sync + 'static,
{
    splitter: SplitterFn<S, Item>,
    mapper: Arc<dyn ShardMapper<Item, ResultItem>>,
    reducer: FanInReducerFn<S, ResultItem>,
    max_parallel_shards: usize,
    per_shard_timeout: Option<Duration>,
    quorum: FanInQuorumPolicy,
    _marker: PhantomData<fn() -> (S, Item, ResultItem)>,
}

impl<S, Item, ResultItem> DynamicMapReduceNode<S, Item, ResultItem>
where
    S: TypedState,
    Item: Send + Sync + 'static,
    ResultItem: Send + Sync + 'static,
{
    pub fn new<SplitF, ReduceF>(
        splitter: SplitF,
        mapper: Arc<dyn ShardMapper<Item, ResultItem>>,
        reducer: ReduceF,
    ) -> Self
    where
        SplitF: Fn(&S, &GraphStateView) -> WorkflowResult<Vec<SendPacket<Item>>>
            + Send
            + Sync
            + 'static,
        ReduceF: Fn(S, Vec<CompletedShard<ResultItem>>, &MapReduceSummary) -> WorkflowResult<S>
            + Send
            + Sync
            + 'static,
    {
        Self {
            splitter: Arc::new(splitter),
            mapper,
            reducer: Arc::new(reducer),
            max_parallel_shards: 16,
            per_shard_timeout: None,
            quorum: FanInQuorumPolicy::RequireAll,
            _marker: PhantomData,
        }
    }

    pub fn from_closures<SplitF, MapF, MapFut, ReduceF>(
        splitter: SplitF,
        mapper: MapF,
        reducer: ReduceF,
    ) -> Self
    where
        SplitF: Fn(&S, &GraphStateView) -> WorkflowResult<Vec<SendPacket<Item>>>
            + Send
            + Sync
            + 'static,
        MapF: Fn(Item, ShardWorkerContext) -> MapFut + Send + Sync + 'static,
        MapFut: Future<Output = WorkflowResult<ShardWorkerOutput<ResultItem>>> + Send + 'static,
        ReduceF: Fn(S, Vec<CompletedShard<ResultItem>>, &MapReduceSummary) -> WorkflowResult<S>
            + Send
            + Sync
            + 'static,
    {
        Self::new(splitter, Arc::new(ClosureShardMapper::new(mapper)), reducer)
    }

    pub fn with_max_parallel_shards(mut self, max_parallel: usize) -> Self {
        self.max_parallel_shards = max_parallel.max(1);
        self
    }

    pub fn with_per_shard_timeout(mut self, timeout: Duration) -> Self {
        self.per_shard_timeout = Some(timeout);
        self
    }

    pub fn with_quorum(mut self, quorum: FanInQuorumPolicy) -> Self {
        self.quorum = quorum;
        self
    }
}

struct RawShardJoinOutcome<R> {
    shard_index: usize,
    shard_id: String,
    duration_ms: u64,
    result: WorkflowResult<ShardWorkerOutput<R>>,
}

#[async_trait]
impl<S, Item, ResultItem> RawNodeHandler for DynamicMapReduceNode<S, Item, ResultItem>
where
    S: TypedState,
    Item: Send + Sync + 'static,
    ResultItem: Serialize + DeserializeOwned + Send + Sync + 'static,
{
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        let wall_timer = Instant::now();
        let before_state = request.project_state::<S>()?;
        let mut packets = (self.splitter)(&before_state, &request.state_view)?;

        // Schedule higher-priority shards earlier when bounded by `max_parallel_shards`,
        // while preserving original `shard_index` for deterministic fan-in ordering!
        packets.sort_by(|a, b| {
            b.priority
                .cmp(&a.priority)
                .then_with(|| a.shard_index.cmp(&b.shard_index))
        });

        let total_shards = packets.len();
        let semaphore = Arc::new(Semaphore::new(self.max_parallel_shards));
        let fanout_token = request.cancel_token.child_token();
        let mut join_set = JoinSet::new();

        for packet in packets {
            let sem = Arc::clone(&semaphore);
            let mapper = Arc::clone(&self.mapper);
            let shard_token = fanout_token.child_token();
            let shard_timeout = match (self.per_shard_timeout, request.effective_timeout) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };
            let ctx = ShardWorkerContext {
                parent_run_id: request.run_id.clone(),
                shard_index: packet.shard_index,
                shard_id: packet.shard_id.clone(),
                cancel_token: shard_token.clone(),
                state_view: request.state_view.clone(),
            };
            let s_idx = packet.shard_index;
            let s_id = packet.shard_id;
            let payload = packet.payload;
            let step_u64 = request.superstep.as_u64();

            join_set.spawn(async move {
                let _permit = sem.acquire_owned().await;
                let timer = Instant::now();
                let res = match shard_timeout {
                    Some(limit) => tokio::select! {
                        biased;
                        () = shard_token.cancelled() => {
                            Err(BudgetError::Cancelled {
                                reason: format!("map shard `{s_id}` cancelled"),
                            }.into())
                        }
                        timed = tokio::time::timeout(limit, mapper.map_shard(payload, ctx)) => {
                            match timed {
                                Ok(inner) => inner,
                                Err(_) => Err(BudgetError::node_timeout(
                                    format!("shard:{s_id}"),
                                    step_u64,
                                    limit,
                                ).into()),
                            }
                        }
                    },
                    None => tokio::select! {
                        biased;
                        () = shard_token.cancelled() => {
                            Err(BudgetError::Cancelled {
                                reason: format!("map shard `{s_id}` cancelled"),
                            }.into())
                        }
                        inner = mapper.map_shard(payload, ctx) => inner,
                    },
                };
                let duration_ms = u64::try_from(timer.elapsed().as_millis()).unwrap_or(u64::MAX);
                RawShardJoinOutcome {
                    shard_index: s_idx,
                    shard_id: s_id,
                    duration_ms,
                    result: res,
                }
            });
        }

        let mut completed_map: BTreeMap<usize, CompletedShard<ResultItem>> = BTreeMap::new();
        let mut telemetry_map: BTreeMap<usize, ShardTelemetry> = BTreeMap::new();
        let mut total_tokens = 0u64;
        let mut total_cost_micros = 0u64;
        let mut max_shard_duration_ms = 0u64;
        let mut first_error: Option<WorkflowError> = None;

        while let Some(joined) = join_set.join_next().await {
            let outcome = joined.map_err(|e| {
                WorkflowError::execution(ExecutionError::NodeTaskJoinError {
                    node_id: request.node_id.as_str().to_owned(),
                    details: format!("map-reduce shard task join error: {e}"),
                })
            })?;

            max_shard_duration_ms = max_shard_duration_ms.max(outcome.duration_ms);
            match outcome.result {
                Ok(worker_out) => {
                    total_tokens = total_tokens.saturating_add(worker_out.tokens_consumed);
                    total_cost_micros =
                        total_cost_micros.saturating_add(worker_out.cost_micros_consumed);
                    telemetry_map.insert(
                        outcome.shard_index,
                        ShardTelemetry {
                            shard_index: outcome.shard_index,
                            shard_id: outcome.shard_id.clone(),
                            succeeded: true,
                            duration_ms: outcome.duration_ms,
                            tokens_consumed: worker_out.tokens_consumed,
                            cost_micros_consumed: worker_out.cost_micros_consumed,
                            error: None,
                        },
                    );
                    completed_map.insert(
                        outcome.shard_index,
                        CompletedShard {
                            shard_index: outcome.shard_index,
                            shard_id: outcome.shard_id,
                            value: worker_out.value,
                        },
                    );
                }
                Err(err) => {
                    telemetry_map.insert(
                        outcome.shard_index,
                        ShardTelemetry {
                            shard_index: outcome.shard_index,
                            shard_id: outcome.shard_id,
                            succeeded: false,
                            duration_ms: outcome.duration_ms,
                            tokens_consumed: 0,
                            cost_micros_consumed: 0,
                            error: Some(err.to_string()),
                        },
                    );
                    if self.quorum.fail_fast_on_first_error() {
                        fanout_token.cancel();
                        join_set.abort_all();
                        return Err(err);
                    }
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        let succeeded_shards = completed_map.len();
        let failed_shards = total_shards.saturating_sub(succeeded_shards);

        if !self.quorum.is_satisfied(total_shards, succeeded_shards) {
            return Err(first_error.unwrap_or_else(|| {
                WorkflowError::node_failed(
                    request.node_id.as_str(),
                    request.superstep.as_u64(),
                    true,
                    format!(
                        "map-reduce fan-in quorum unsatisfied: {succeeded_shards}/{total_shards} succeeded"
                    ),
                )
            }));
        }

        let wall_time_ms = u64::try_from(wall_timer.elapsed().as_millis()).unwrap_or(u64::MAX);
        let summary = MapReduceSummary {
            total_shards,
            succeeded_shards,
            failed_shards,
            wall_time_ms,
            max_shard_duration_ms,
            total_tokens,
            total_cost_micros,
            shards: telemetry_map.into_values().collect(),
        };

        let ordered_results: Vec<CompletedShard<ResultItem>> =
            completed_map.into_values().collect();
        let after_state = (self.reducer)(before_state.clone(), ordered_results, &summary)?;

        let out = NodeExecutionOutput::from_typed_transition(&before_state, &after_state)?
            .with_tokens(total_tokens)
            .with_cost_micros(total_cost_micros)
            .with_artifact("map_reduce_summary", serde_json::to_value(&summary)?);

        Ok(out)
    }
}

impl<S: TypedState> StateGraph<S> {
    /// Registers a dynamic `Send` fan-out / fan-in map-reduce vertex on `self`.
    pub fn add_map_reduce_node<Item, ResultItem>(
        &mut self,
        node_id: impl Into<String>,
        metadata: NodeMetadata,
        map_reduce: DynamicMapReduceNode<S, Item, ResultItem>,
    ) -> WorkflowResult<&mut Self>
    where
        Item: Send + Sync + 'static,
        ResultItem: Serialize + DeserializeOwned + Send + Sync + 'static,
    {
        self.add_handler_node(node_id, metadata, Arc::new(map_reduce))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::types::RunStatus;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct CorpusAnalysisState {
        chunks: Vec<String>,
        digest: String,
        failed_count: usize,
    }

    #[tokio::test]
    async fn dynamic_send_map_reduce_preserves_shard_order_and_honors_quorum() {
        let mr_node = DynamicMapReduceNode::from_closures(
            |st: &CorpusAnalysisState, _view| {
                Ok(st
                    .chunks
                    .iter()
                    .enumerate()
                    .map(|(idx, text)| SendPacket::new(idx, format!("shard_{idx}"), text.clone()))
                    .collect())
            },
            |chunk: String, ctx: ShardWorkerContext| async move {
                // Intentionally delay earlier shards longer to prove fan-in ordering is deterministic!
                let delay_ms = (5usize.saturating_sub(ctx.shard_index)) as u64 * 4;
                tokio::time::sleep(Duration::from_millis(delay_ms)).await;
                if chunk == "POISON" {
                    return Err(WorkflowError::node_failed(
                        ctx.shard_id,
                        0,
                        true,
                        "corrupt chunk",
                    ));
                }
                Ok(ShardWorkerOutput::new(chunk.to_uppercase()).with_tokens(25))
            },
            |mut st, completed, summary| {
                let parts: Vec<String> = completed.into_iter().map(|c| c.value).collect();
                st.digest = parts.join("-");
                st.failed_count = summary.failed_shards;
                Ok(st)
            },
        )
        .with_max_parallel_shards(4)
        .with_quorum(FanInQuorumPolicy::MinimumPercent { min_percent: 75 });

        let mut g = StateGraph::<CorpusAnalysisState>::new("corpus_mapreduce").unwrap();
        g.add_map_reduce_node("analyze_chunks", NodeMetadata::default(), mr_node)
            .unwrap()
            .add_entry_edge("analyze_chunks")
            .unwrap()
            .add_finish_edge("analyze_chunks")
            .unwrap();

        let compiled = g.compile().unwrap();
        let report = compiled
            .run(CorpusAnalysisState {
                chunks: vec![
                    "alpha".to_owned(),
                    "POISON".to_owned(),
                    "beta".to_owned(),
                    "gamma".to_owned(),
                ],
                ..Default::default()
            })
            .await
            .unwrap();

        assert_eq!(report.status, RunStatus::Completed);
        assert_eq!(report.final_state.digest, "ALPHA-BETA-GAMMA");
        assert_eq!(report.final_state.failed_count, 1);
        assert_eq!(report.budget_usage.tokens_consumed, 75);
    }
}
