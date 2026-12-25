use std::collections::{BTreeSet, VecDeque};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::broadcast;

use crate::workflow_graph::budget::BudgetUsageSnapshot;
use crate::workflow_graph::error::WorkflowResult;
use crate::workflow_graph::observer::SuperstepObserver;
use crate::workflow_graph::state_store::{GraphStateView, StateDiff};
use crate::workflow_graph::types::{
    NodeExecutionMetric, NodeId, RunId, RunStatus, SuperstepIndex, SuperstepMetrics, WorkflowId,
    current_epoch_ms,
};

/// Default broadcast channel buffer size for live subscribers.
pub const DEFAULT_STREAM_CHANNEL_CAPACITY: usize = 512;
/// Default recent-event replay buffer retained for late-joining SSE/WebSocket consumers.
pub const DEFAULT_REPLAY_RING_CAPACITY: usize = 1_024;

/// LangGraph-inspired multi-mode event stream category.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StreamMode {
    /// Emits complete consolidated channel state snapshots after every superstep commit.
    Values,
    /// Emits incremental `StateDiff` channel deltas after every superstep commit.
    Updates,
    /// Emits run/superstep/node lifecycle start & completion telemetry packets.
    Lifecycle,
    /// Emits intra-node custom streaming chunks (e.g., live LLM token deltas or tool progress).
    CustomTokens,
}

/// Subscription filter narrowing events delivered to a consumer by run, mode, or node set.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamSubscriptionFilter {
    pub run_id: Option<RunId>,
    /// Empty set accepts all `StreamMode`s; non-empty restricts delivery to listed modes.
    pub modes: BTreeSet<StreamMode>,
    /// Optional allowlist of producer `NodeId`s.
    pub nodes: Option<BTreeSet<NodeId>>,
}

impl StreamSubscriptionFilter {
    pub fn all() -> Self {
        Self::default()
    }

    pub fn for_run(run_id: RunId) -> Self {
        Self {
            run_id: Some(run_id),
            ..Self::default()
        }
    }

    pub fn with_mode(mut self, mode: StreamMode) -> Self {
        self.modes.insert(mode);
        self
    }

    pub fn with_nodes<I>(mut self, nodes: I) -> Self
    where
        I: IntoIterator<Item = NodeId>,
    {
        self.nodes = Some(nodes.into_iter().collect());
        self
    }

    pub fn matches(&self, event: &StreamEnvelope) -> bool {
        if let Some(target_run) = &self.run_id
            && &event.run_id != target_run
        {
            return false;
        }
        if !self.modes.is_empty() && !self.modes.contains(&event.mode) {
            return false;
        }
        if let Some(allowed_nodes) = &self.nodes {
            match &event.node_id {
                Some(n) if allowed_nodes.contains(n) => {}
                _ => return false,
            }
        }
        true
    }
}

/// Sequenced event envelope broadcast over the `WorkflowEventBus`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StreamEnvelope {
    pub sequence: u64,
    pub timestamp_ms: u64,
    pub workflow_id: Option<WorkflowId>,
    pub run_id: RunId,
    pub superstep: SuperstepIndex,
    pub mode: StreamMode,
    pub node_id: Option<NodeId>,
    pub event_name: String,
    pub payload: Value,
}

/// Lightweight handle clonable into running node closures for emitting real-time intra-node
/// LLM token deltas or tool progress updates (`StreamMode::CustomTokens`).
#[derive(Clone)]
pub struct NodeStreamEmitter {
    bus: WorkflowEventBus,
    workflow_id: Option<WorkflowId>,
    run_id: RunId,
    superstep: SuperstepIndex,
    node_id: NodeId,
}

impl NodeStreamEmitter {
    pub fn emit_token(&self, token_delta: impl Into<String>) -> u64 {
        self.bus.publish_raw(
            self.workflow_id.clone(),
            self.run_id.clone(),
            self.superstep,
            StreamMode::CustomTokens,
            Some(self.node_id.clone()),
            "token_delta",
            json!({ "delta": token_delta.into() }),
        )
    }

    pub fn emit_custom(&self, event_name: impl Into<String>, payload: Value) -> u64 {
        self.bus.publish_raw(
            self.workflow_id.clone(),
            self.run_id.clone(),
            self.superstep,
            StreamMode::CustomTokens,
            Some(self.node_id.clone()),
            event_name,
            payload,
        )
    }
}

/// Filtered asynchronous receiver subscribed to a `WorkflowEventBus`.
pub struct FilteredStreamReceiver {
    rx: broadcast::Receiver<StreamEnvelope>,
    filter: StreamSubscriptionFilter,
    lagged_dropped_events: u64,
}

impl FilteredStreamReceiver {
    /// Awaits the next matching `StreamEnvelope`, returning `None` only when all bus senders drop.
    pub async fn next_event(&mut self) -> Option<StreamEnvelope> {
        loop {
            match self.rx.recv().await {
                Ok(env) => {
                    if self.filter.matches(&env) {
                        return Some(env);
                    }
                }
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    self.lagged_dropped_events =
                        self.lagged_dropped_events.saturating_add(skipped);
                }
                Err(broadcast::error::RecvError::Closed) => return None,
            }
        }
    }

    /// Non-blocking drain of all currently queued matching events.
    pub fn try_drain(&mut self) -> Vec<StreamEnvelope> {
        let mut out = Vec::new();
        loop {
            match self.rx.try_recv() {
                Ok(env) => {
                    if self.filter.matches(&env) {
                        out.push(env);
                    }
                }
                Err(broadcast::error::TryRecvError::Lagged(skipped)) => {
                    self.lagged_dropped_events =
                        self.lagged_dropped_events.saturating_add(skipped);
                }
                Err(
                    broadcast::error::TryRecvError::Empty
                    | broadcast::error::TryRecvError::Closed,
                ) => break,
            }
        }
        out
    }

    pub fn lagged_dropped_events(&self) -> u64 {
        self.lagged_dropped_events
    }
}

/// Multi-consumer real-time streaming event bus combining `tokio::sync::broadcast`
/// with a bounded replay ring buffer for gap-free historical cursor catchup.
#[derive(Clone)]
pub struct WorkflowEventBus {
    sender: broadcast::Sender<StreamEnvelope>,
    replay_ring: Arc<Mutex<VecDeque<StreamEnvelope>>>,
    replay_capacity: usize,
    next_sequence: Arc<AtomicU64>,
}

impl std::fmt::Debug for WorkflowEventBus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WorkflowEventBus")
            .field("subscriber_count", &self.sender.receiver_count())
            .field("replay_capacity", &self.replay_capacity)
            .finish()
    }
}

impl Default for WorkflowEventBus {
    fn default() -> Self {
        Self::new(DEFAULT_STREAM_CHANNEL_CAPACITY, DEFAULT_REPLAY_RING_CAPACITY)
    }
}

impl WorkflowEventBus {
    pub fn new(channel_capacity: usize, replay_capacity: usize) -> Self {
        let (sender, _) = broadcast::channel(channel_capacity.max(16));
        Self {
            sender,
            replay_ring: Arc::new(Mutex::new(VecDeque::with_capacity(
                replay_capacity.min(1_024),
            ))),
            replay_capacity,
            next_sequence: Arc::new(AtomicU64::new(1)),
        }
    }

    pub fn subscriber_count(&self) -> usize {
        self.sender.receiver_count()
    }

    pub fn subscribe(&self, filter: StreamSubscriptionFilter) -> FilteredStreamReceiver {
        FilteredStreamReceiver {
            rx: self.sender.subscribe(),
            filter,
            lagged_dropped_events: 0,
        }
    }

    /// Reads retained historical events with `sequence >= from_sequence_inclusive` matching `filter`.
    pub fn replay_since(
        &self,
        from_sequence_inclusive: u64,
        filter: &StreamSubscriptionFilter,
    ) -> Vec<StreamEnvelope> {
        let Ok(guard) = self.replay_ring.lock() else {
            return Vec::new();
        };
        guard
            .iter()
            .filter(|e| e.sequence >= from_sequence_inclusive && filter.matches(e))
            .cloned()
            .collect()
    }

    /// Creates a scoped `NodeStreamEmitter` for intra-node token/progress streaming.
    pub fn node_emitter(
        &self,
        workflow_id: Option<WorkflowId>,
        run_id: RunId,
        superstep: SuperstepIndex,
        node_id: NodeId,
    ) -> NodeStreamEmitter {
        NodeStreamEmitter {
            bus: self.clone(),
            workflow_id,
            run_id,
            superstep,
            node_id,
        }
    }

    pub fn publish_raw(
        &self,
        workflow_id: Option<WorkflowId>,
        run_id: RunId,
        superstep: SuperstepIndex,
        mode: StreamMode,
        node_id: Option<NodeId>,
        event_name: impl Into<String>,
        payload: Value,
    ) -> u64 {
        let seq = self.next_sequence.fetch_add(1, Ordering::SeqCst);
        let envelope = StreamEnvelope {
            sequence: seq,
            timestamp_ms: current_epoch_ms(),
            workflow_id,
            run_id,
            superstep,
            mode,
            node_id,
            event_name: event_name.into(),
            payload,
        };

        if self.replay_capacity > 0
            && let Ok(mut ring) = self.replay_ring.lock()
        {
            ring.push_back(envelope.clone());
            while ring.len() > self.replay_capacity {
                ring.pop_front();
            }
        }
        let _ = self.sender.send(envelope);
        seq
    }
}

/// `SuperstepObserver` bridging Pregel BSP execution directly onto a `WorkflowEventBus`
/// across `Lifecycle`, `Updates`, and `Values` stream modes.
pub struct StreamingEventBusObserver {
    bus: WorkflowEventBus,
    emit_full_values: bool,
}

impl StreamingEventBusObserver {
    pub fn new(bus: WorkflowEventBus) -> Self {
        Self {
            bus,
            emit_full_values: true,
        }
    }

    pub fn with_emit_full_values(mut self, enabled: bool) -> Self {
        self.emit_full_values = enabled;
        self
    }

    pub fn bus(&self) -> &WorkflowEventBus {
        &self.bus
    }
}

#[async_trait]
impl SuperstepObserver for StreamingEventBusObserver {
    async fn on_run_started(
        &self,
        workflow_id: &WorkflowId,
        run_id: &RunId,
        initial_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        self.bus.publish_raw(
            Some(workflow_id.clone()),
            run_id.clone(),
            initial_view.superstep(),
            StreamMode::Lifecycle,
            None,
            "run_started",
            json!({
                "fingerprint": initial_view.fingerprint(),
                "version": initial_view.version(),
            }),
        );
        if self.emit_full_values {
            self.bus.publish_raw(
                Some(workflow_id.clone()),
                run_id.clone(),
                initial_view.superstep(),
                StreamMode::Values,
                None,
                "initial_values",
                serde_json::to_value(initial_view.raw_channels())?,
            );
        }
        Ok(())
    }

    async fn on_superstep_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        frontier: &[NodeId],
        _state_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        self.bus.publish_raw(
            None,
            run_id.clone(),
            superstep,
            StreamMode::Lifecycle,
            None,
            "superstep_started",
            json!({ "frontier": frontier }),
        );
        Ok(())
    }

    async fn on_node_started(
        &self,
        run_id: &RunId,
        superstep: SuperstepIndex,
        node_id: &NodeId,
        attempt: u32,
    ) -> WorkflowResult<()> {
        self.bus.publish_raw(
            None,
            run_id.clone(),
            superstep,
            StreamMode::Lifecycle,
            Some(node_id.clone()),
            "node_started",
            json!({ "attempt": attempt }),
        );
        Ok(())
    }

    async fn on_node_completed(
        &self,
        run_id: &RunId,
        metric: &NodeExecutionMetric,
    ) -> WorkflowResult<()> {
        self.bus.publish_raw(
            None,
            run_id.clone(),
            metric.superstep,
            StreamMode::Lifecycle,
            Some(metric.node_id.clone()),
            "node_completed",
            serde_json::to_value(metric)?,
        );
        Ok(())
    }

    async fn on_superstep_committed(
        &self,
        run_id: &RunId,
        metrics: &SuperstepMetrics,
        diff: &StateDiff,
        post_commit_view: &GraphStateView,
    ) -> WorkflowResult<()> {
        self.bus.publish_raw(
            None,
            run_id.clone(),
            metrics.superstep,
            StreamMode::Updates,
            None,
            "superstep_updates",
            serde_json::to_value(diff)?,
        );
        if self.emit_full_values {
            self.bus.publish_raw(
                None,
                run_id.clone(),
                metrics.superstep,
                StreamMode::Values,
                None,
                "superstep_values",
                serde_json::to_value(post_commit_view.raw_channels())?,
            );
        }
        Ok(())
    }

    async fn on_run_finished(
        &self,
        workflow_id: &WorkflowId,
        run_id: &RunId,
        status: RunStatus,
        final_view: &GraphStateView,
        budget: &BudgetUsageSnapshot,
    ) -> WorkflowResult<()> {
        self.bus.publish_raw(
            Some(workflow_id.clone()),
            run_id.clone(),
            final_view.superstep(),
            StreamMode::Lifecycle,
            None,
            "run_finished",
            json!({
                "status": status,
                "fingerprint": final_view.fingerprint(),
                "budget": budget,
            }),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::graph::StateGraph;
    use crate::workflow_graph::pregel::ExecutionConfig;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, Serialize, Deserialize)]
    struct ChatStreamState {
        reply: String,
    }

    #[tokio::test]
    async fn streaming_event_bus_delivers_filtered_live_tokens_updates_and_historical_replay() {
        let bus = WorkflowEventBus::new(128, 256);
        let mut token_rx =
            bus.subscribe(StreamSubscriptionFilter::all().with_mode(StreamMode::CustomTokens));
        let mut update_rx =
            bus.subscribe(StreamSubscriptionFilter::all().with_mode(StreamMode::Updates));

        let bus_for_node = bus.clone();
        let mut g = StateGraph::<ChatStreamState>::new("stream_chat").unwrap();
        g.add_node("generate", move |mut st, req| {
            let b = bus_for_node.clone();
            async move {
                let emitter = b.node_emitter(
                    Some(req.workflow_id),
                    req.run_id,
                    req.superstep,
                    req.node_id,
                );
                emitter.emit_token("Hello ");
                emitter.emit_token("world!");
                st.reply = "Hello world!".to_owned();
                Ok(st)
            }
        })
        .unwrap()
        .add_entry_edge("generate")
        .unwrap()
        .add_finish_edge("generate")
        .unwrap();

        let obs = Arc::new(StreamingEventBusObserver::new(bus.clone()));
        let cfg = ExecutionConfig::default().with_observer(obs);
        let rep = g
            .compile()
            .unwrap()
            .run_with_config(ChatStreamState::default(), cfg)
            .await
            .unwrap();

        let tokens = token_rx.try_drain();
        assert_eq!(tokens.len(), 2);
        assert_eq!(tokens[0].payload["delta"], "Hello ");
        assert_eq!(tokens[1].payload["delta"], "world!");

        let updates = update_rx.try_drain();
        assert_eq!(updates.len(), 1);

        // Late subscriber catches up all events for `rep.run_id` from sequence 1 via replay ring!
        let replayed = bus.replay_since(1, &StreamSubscriptionFilter::for_run(rep.run_id));
        assert!(replayed.len() >= 8);
    }
}
