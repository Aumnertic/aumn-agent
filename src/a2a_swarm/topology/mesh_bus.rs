//! Hierarchical Pub/Sub & Request-Reply Swarm Mesh Event Bus (`SwarmMeshBus`) with NATS/MQTT-Style
//! Wildcard Topic Routing (`*` Single-Token & `#` Multi-Level), Causal Envelope Lineage, and
//! Bounded Replay Log.

use std::collections::{BTreeMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};
use crate::a2a_swarm::topology::AgentId;

/// Causal message envelope routed across a [`SwarmMeshBus`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MeshEnvelope {
    /// Globally unique envelope UUID.
    pub envelope_id: String,
    /// Dot-delimited hierarchical topic (e.g., `"swarm.task.code_review.completed"`).
    pub topic: String,
    /// Publishing agent ID.
    pub sender_id: AgentId,
    /// End-to-end workflow correlation ID preserved across downstream reactions.
    pub correlation_id: String,
    /// Optional `envelope_id` of the upstream event that directly caused this publication.
    pub causation_id: Option<String>,
    /// Optional reply-to inbox topic for request-reply interactions.
    pub reply_to: Option<String>,
    /// Hop count incremented whenever an event is re-published or bridged (prevents storm loops).
    pub ttl_hops_remaining: u8,
    /// Structured JSON payload.
    pub payload: Value,
    /// Publication timestamp in UNIX epoch milliseconds.
    pub published_at_ms: i64,
}

impl MeshEnvelope {
    /// Constructs a new root [`MeshEnvelope`] with a fresh `correlation_id` and `ttl_hops_remaining = 16`.
    pub fn new(
        topic: impl Into<String>,
        sender_id: impl Into<String>,
        payload: Value,
    ) -> Self {
        let eid = Uuid::new_v4().to_string();
        Self {
            envelope_id: eid.clone(),
            topic: topic.into(),
            sender_id: sender_id.into(),
            correlation_id: eid,
            causation_id: None,
            reply_to: None,
            ttl_hops_remaining: 16,
            payload,
            published_at_ms: epoch_ms_now(),
        }
    }

    /// Derives a causally linked child envelope inheriting `correlation_id` and decrementing TTL hops.
    pub fn derive_child(
        &self,
        next_topic: impl Into<String>,
        sender_id: impl Into<String>,
        payload: Value,
    ) -> A2aResult<Self> {
        if self.ttl_hops_remaining == 0 {
            return Err(A2aError::Orchestration(format!(
                "mesh envelope TTL exhausted deriving from `{}` on topic `{}`",
                self.envelope_id, self.topic
            )));
        }
        Ok(Self {
            envelope_id: Uuid::new_v4().to_string(),
            topic: next_topic.into(),
            sender_id: sender_id.into(),
            correlation_id: self.correlation_id.clone(),
            causation_id: Some(self.envelope_id.clone()),
            reply_to: None,
            ttl_hops_remaining: self.ttl_hops_remaining - 1,
            payload,
            published_at_ms: epoch_ms_now(),
        })
    }
}

/// Checks whether a dot-delimited concrete `topic` (e.g., `"swarm.audit.rust.done"`) matches a
/// subscription `pattern` supporting:
/// - `*` (matches exactly one dot-separated segment)
/// - `#` or `>` as terminal token (matches zero or more trailing segments).
pub fn topic_matches_pattern(pattern: &str, topic: &str) -> bool {
    let pat_segs: Vec<&str> = pattern.split('.').filter(|s| !s.is_empty()).collect();
    let top_segs: Vec<&str> = topic.split('.').filter(|s| !s.is_empty()).collect();

    let mut pi = 0_usize;
    let mut ti = 0_usize;

    while pi < pat_segs.len() {
        let p = pat_segs[pi];
        if p == "#" || p == ">" {
            return true;
        }
        if ti >= top_segs.len() {
            return false;
        }
        if p != "*" && p != top_segs[ti] {
            return false;
        }
        pi += 1;
        ti += 1;
    }

    ti == top_segs.len()
}

struct SubscriberEntry {
    subscription_id: String,
    subscriber_agent: AgentId,
    pattern: String,
    tx: mpsc::Sender<MeshEnvelope>,
}

/// Active subscription receiver returned by [`SwarmMeshBus::subscribe`].
pub struct MeshSubscription {
    subscription_id: String,
    rx: mpsc::Receiver<MeshEnvelope>,
}

impl MeshSubscription {
    /// Unique subscription handle ID.
    pub fn id(&self) -> &str {
        &self.subscription_id
    }

    /// Awaits the next matching [`MeshEnvelope`].
    pub async fn recv(&mut self) -> Option<MeshEnvelope> {
        self.rx.recv().await
    }

    /// Non-blocking poll for the next queued [`MeshEnvelope`].
    pub fn try_recv(&mut self) -> Option<MeshEnvelope> {
        self.rx.try_recv().ok()
    }
}

/// Telemetry counters tracked by [`SwarmMeshBus`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshBusMetrics {
    /// Total envelopes published.
    pub published_count: u64,
    /// Total fan-out deliveries enqueued across matching subscribers.
    pub delivered_fanout_count: u64,
    /// Envelopes published with zero matching subscribers or full channel buffers.
    pub dropped_or_unrouted_count: u64,
}

/// Asynchronous multi-agent pub/sub and request-reply topic mesh bus.
#[derive(Clone)]
pub struct SwarmMeshBus {
    subscribers: Arc<RwLock<Vec<SubscriberEntry>>>,
    pending_replies: Arc<Mutex<BTreeMap<String, oneshot::Sender<MeshEnvelope>>>>,
    replay_ring: Arc<Mutex<VecDeque<MeshEnvelope>>>,
    metrics: Arc<Mutex<MeshBusMetrics>>,
    replay_capacity: usize,
    channel_buffer: usize,
}

impl Default for SwarmMeshBus {
    fn default() -> Self {
        Self::new(512, 128)
    }
}

impl SwarmMeshBus {
    /// Creates a new [`SwarmMeshBus`] retaining up to `replay_capacity` recent envelopes and
    /// allocating `channel_buffer` slots per subscriber.
    pub fn new(replay_capacity: usize, channel_buffer: usize) -> Self {
        Self {
            subscribers: Arc::new(RwLock::new(Vec::new())),
            pending_replies: Arc::new(Mutex::new(BTreeMap::new())),
            replay_ring: Arc::new(Mutex::new(VecDeque::new())),
            metrics: Arc::new(Mutex::new(MeshBusMetrics::default())),
            replay_capacity: replay_capacity.max(16),
            channel_buffer: channel_buffer.max(8),
        }
    }

    /// Registers a wildcard topic subscription (`pattern`, e.g. `"swarm.worker.*.status"` or `"swarm.#"`).
    pub fn subscribe(
        &self,
        subscriber_agent: impl Into<String>,
        pattern: impl Into<String>,
    ) -> A2aResult<MeshSubscription> {
        let pat = pattern.into();
        if pat.trim().is_empty() {
            return Err(A2aError::Orchestration(
                "mesh subscription pattern must not be empty".to_owned(),
            ));
        }
        let sub_id = Uuid::new_v4().to_string();
        let (tx, rx) = mpsc::channel(self.channel_buffer);
        let mut guard = self
            .subscribers
            .write()
            .map_err(|_| A2aError::Storage("mesh subscribers lock poisoned".to_owned()))?;
        guard.push(SubscriberEntry {
            subscription_id: sub_id.clone(),
            subscriber_agent: subscriber_agent.into(),
            pattern: pat,
            tx,
        });
        Ok(MeshSubscription {
            subscription_id: sub_id,
            rx,
        })
    }

    /// Unsubscribes a previously created subscription by ID, returning `true` if removed.
    pub fn unsubscribe(&self, subscription_id: &str) -> A2aResult<bool> {
        let mut guard = self
            .subscribers
            .write()
            .map_err(|_| A2aError::Storage("mesh subscribers lock poisoned".to_owned()))?;
        let before = guard.len();
        guard.retain(|s| s.subscription_id != subscription_id);
        Ok(before != guard.len())
    }

    /// Publishes `envelope` to the replay log, any correlated request-reply waiter, and all
    /// wildcard-matching topic subscribers. Returns the number of subscribers notified.
    pub fn publish(&self, envelope: MeshEnvelope) -> A2aResult<usize> {
        if envelope.topic.trim().is_empty() || envelope.topic.contains(['*', '#', '>']) {
            return Err(A2aError::Orchestration(format!(
                "publish topic `{}` must be a concrete non-wildcard topic",
                envelope.topic
            )));
        }

        if let Ok(mut ring) = self.replay_ring.lock() {
            while ring.len() >= self.replay_capacity {
                ring.pop_front();
            }
            ring.push_back(envelope.clone());
        }

        let mut delivered = 0_usize;

        // Check direct reply inbox waiter first (`_inbox.<uuid>`).
        if let Ok(mut waiters) = self.pending_replies.lock()
            && let Some(waiter_tx) = waiters.remove(&envelope.topic)
            && waiter_tx.send(envelope.clone()).is_ok()
        {
            delivered += 1;
        }

        let mut stale_ids = Vec::new();
        {
            let guard = self
                .subscribers
                .read()
                .map_err(|_| A2aError::Storage("mesh subscribers lock poisoned".to_owned()))?;
            for sub in guard.iter() {
                if sub.subscriber_agent == envelope.sender_id {
                    continue;
                }
                if topic_matches_pattern(&sub.pattern, &envelope.topic) {
                    match sub.tx.try_send(envelope.clone()) {
                        Ok(()) => delivered += 1,
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            stale_ids.push(sub.subscription_id.clone());
                        }
                        Err(mpsc::error::TrySendError::Full(_)) => {}
                    }
                }
            }
        }

        if !stale_ids.is_empty()
            && let Ok(mut w_guard) = self.subscribers.write()
        {
            w_guard.retain(|s| !stale_ids.contains(&s.subscription_id));
        }

        if let Ok(mut m) = self.metrics.lock() {
            m.published_count += 1;
            m.delivered_fanout_count += delivered as u64;
            if delivered == 0 {
                m.dropped_or_unrouted_count += 1;
            }
        }

        Ok(delivered)
    }

    /// Publishes a request carrying an ephemeral `reply_to` inbox topic and awaits the correlated
    /// response up to `timeout`.
    pub async fn request_reply(
        &self,
        topic: impl Into<String>,
        sender_id: impl Into<String>,
        payload: Value,
        timeout: Duration,
    ) -> A2aResult<MeshEnvelope> {
        let inbox_topic = format!("_inbox.{}", Uuid::new_v4());
        let (tx, rx) = oneshot::channel();
        {
            let mut waiters = self
                .pending_replies
                .lock()
                .map_err(|_| A2aError::Storage("pending_replies mutex poisoned".to_owned()))?;
            waiters.insert(inbox_topic.clone(), tx);
        }

        let mut req = MeshEnvelope::new(topic, sender_id, payload);
        req.reply_to = Some(inbox_topic.clone());
        let notified = self.publish(req)?;
        if notified == 0 {
            if let Ok(mut waiters) = self.pending_replies.lock() {
                waiters.remove(&inbox_topic);
            }
            return Err(A2aError::Orchestration(
                "request_reply failed: zero subscribers listening on target topic".to_owned(),
            ));
        }

        match tokio::time::timeout(timeout, rx).await {
            Ok(Ok(reply)) => Ok(reply),
            Ok(Err(_closed)) => Err(A2aError::Orchestration(
                "request_reply inbox channel closed prematurely".to_owned(),
            )),
            Err(_elapsed) => {
                if let Ok(mut waiters) = self.pending_replies.lock() {
                    waiters.remove(&inbox_topic);
                }
                Err(A2aError::Orchestration(format!(
                    "request_reply timed out after {}ms",
                    timeout.as_millis()
                )))
            }
        }
    }

    /// Sends a reply to an incoming `request` envelope if `request.reply_to` is present.
    pub fn reply_to(
        &self,
        request: &MeshEnvelope,
        responder_id: impl Into<String>,
        payload: Value,
    ) -> A2aResult<usize> {
        let reply_topic = request.reply_to.as_ref().ok_or_else(|| {
            A2aError::Orchestration("incoming envelope has no `reply_to` inbox topic".to_owned())
        })?;
        let child = request.derive_child(reply_topic.clone(), responder_id, payload)?;
        self.publish(child)
    }

    /// Queries the bounded replay ring for historical envelopes matching `pattern` (and optional `correlation_id`).
    pub fn replay_matching(
        &self,
        pattern: &str,
        correlation_id: Option<&str>,
    ) -> Vec<MeshEnvelope> {
        let Ok(ring) = self.replay_ring.lock() else {
            return Vec::new();
        };
        ring.iter()
            .filter(|env| topic_matches_pattern(pattern, &env.topic))
            .filter(|env| correlation_id.is_none_or(|cid| env.correlation_id == cid))
            .cloned()
            .collect()
    }

    /// Snapshots current bus routing metrics.
    pub fn metrics(&self) -> MeshBusMetrics {
        self.metrics.lock().map(|m| m.clone()).unwrap_or_default()
    }
}
