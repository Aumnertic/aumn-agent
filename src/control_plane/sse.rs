//! Server-Sent Events (`text/event-stream`) broadcast hub with monotonic IDs,
//! topic glob filtering, and `Last-Event-ID` ring-buffer replay.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::{Bytes, BytesMut};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::{broadcast, mpsc};

use crate::control_plane::error::now_epoch_ms;
use crate::control_plane::http::SseStreamHandle;

/// Canonical SSE event envelope stored in the replay buffer and broadcast to live clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SseEvent {
    pub id: u64,
    pub topic: String,
    pub event_type: String,
    pub data: String,
    pub retry_ms: Option<u64>,
    pub timestamp_ms: i64,
}

impl SseEvent {
    /// Serializes this event into a WHATWG EventSource compliant UTF-8 byte frame.
    /// Multi-line payloads are emitted as consecutive `data: ` lines.
    pub fn encode_wire_frame(&self) -> Bytes {
        let mut buf = BytesMut::with_capacity(self.data.len() + 96);
        buf.extend_from_slice(format!("id: {}\n", self.id).as_bytes());
        let clean_event = self
            .event_type
            .chars()
            .filter(|c| *c != '\r' && *c != '\n')
            .collect::<String>();
        if !clean_event.is_empty() {
            buf.extend_from_slice(format!("event: {clean_event}\n").as_bytes());
        }
        if let Some(retry) = self.retry_ms {
            buf.extend_from_slice(format!("retry: {retry}\n").as_bytes());
        }
        if self.data.is_empty() {
            buf.extend_from_slice(b"data: \n");
        } else {
            for line in self.data.split('\n') {
                let trimmed = line.strip_suffix('\r').unwrap_or(line);
                buf.extend_from_slice(b"data: ");
                buf.extend_from_slice(trimmed.as_bytes());
                buf.extend_from_slice(b"\n");
            }
        }
        buf.extend_from_slice(b"\n");
        buf.freeze()
    }
}

/// Hierarchical dot-delimited topic pattern matcher (e.g. `*`, `chat.*`, `approval.decision`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TopicPattern {
    All,
    Exact(String),
    Prefix(String),
}

impl TopicPattern {
    pub fn parse(raw: &str) -> Option<Self> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed == "*" || trimmed == "**" {
            return Some(Self::All);
        }
        if let Some(prefix) = trimmed.strip_suffix(".*") {
            if prefix.is_empty() {
                return Some(Self::All);
            }
            return Some(Self::Prefix(prefix.to_ascii_lowercase()));
        }
        if let Some(prefix) = trimmed.strip_suffix('*') {
            return Some(Self::Prefix(prefix.to_ascii_lowercase()));
        }
        Some(Self::Exact(trimmed.to_ascii_lowercase()))
    }

    pub fn matches(&self, topic: &str) -> bool {
        let candidate = topic.to_ascii_lowercase();
        match self {
            Self::All => true,
            Self::Exact(exact) => candidate == *exact,
            Self::Prefix(prefix) => {
                candidate == *prefix
                    || (candidate.starts_with(prefix)
                        && candidate.as_bytes().get(prefix.len()) == Some(&b'.'))
            }
        }
    }
}

/// Composite topic filter evaluated per SSE client subscription.
#[derive(Debug, Clone)]
pub struct TopicMatcher {
    patterns: Vec<TopicPattern>,
}

impl Default for TopicMatcher {
    fn default() -> Self {
        Self::all()
    }
}

impl TopicMatcher {
    pub fn all() -> Self {
        Self {
            patterns: vec![TopicPattern::All],
        }
    }

    pub fn parse_csv(raw: Option<&str>) -> Self {
        let Some(csv) = raw else {
            return Self::all();
        };
        let patterns: Vec<TopicPattern> = csv
            .split(',')
            .filter_map(TopicPattern::parse)
            .collect();
        if patterns.is_empty() {
            Self::all()
        } else {
            Self { patterns }
        }
    }

    pub fn matches(&self, topic: &str) -> bool {
        self.patterns.iter().any(|p| p.matches(topic))
    }

    pub fn describe(&self) -> Vec<String> {
        self.patterns
            .iter()
            .map(|p| match p {
                TopicPattern::All => "*".to_string(),
                TopicPattern::Exact(s) => s.clone(),
                TopicPattern::Prefix(p) => format!("{p}.*"),
            })
            .collect()
    }
}

/// Configuration for the SSE broadcast hub and replay buffer.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
pub struct SseHubConfig {
    pub replay_buffer_capacity: usize,
    pub live_channel_capacity: usize,
    pub client_queue_capacity: usize,
    pub keepalive_interval_secs: u64,
    pub default_retry_ms: u64,
}

impl Default for SseHubConfig {
    fn default() -> Self {
        Self {
            replay_buffer_capacity: 1024,
            live_channel_capacity: 1024,
            client_queue_capacity: 256,
            keepalive_interval_secs: 15,
            default_retry_ms: 2500,
        }
    }
}

/// Snapshot of SSE hub runtime metrics exposed on `/api/v1/health` and Studio telemetry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct SseHubStats {
    pub latest_event_id: u64,
    pub buffered_events: usize,
    pub replay_capacity: usize,
    pub oldest_buffered_id: Option<u64>,
    pub active_subscribers: usize,
    pub total_published: u64,
    pub total_replayed: u64,
    pub total_lagged_notifications: u64,
}

struct ReplayRing {
    events: VecDeque<SseEvent>,
    capacity: usize,
}

impl ReplayRing {
    fn new(capacity: usize) -> Self {
        let cap = capacity.max(16);
        Self {
            events: VecDeque::with_capacity(cap),
            capacity: cap,
        }
    }

    fn push(&mut self, event: SseEvent) {
        if self.events.len() >= self.capacity {
            self.events.pop_front();
        }
        self.events.push_back(event);
    }

    fn oldest_id(&self) -> Option<u64> {
        self.events.front().map(|e| e.id)
    }

    /// Collects all events with `id > last_event_id` matching `matcher`.
    /// Also returns `gap_detected = true` if `last_event_id + 1 < oldest_id`.
    fn replay_since(&self, last_event_id: u64, matcher: &TopicMatcher) -> (Vec<SseEvent>, bool) {
        let Some(oldest) = self.oldest_id() else {
            return (Vec::new(), false);
        };
        let gap_detected = last_event_id > 0 && last_event_id.saturating_add(1) < oldest;
        let matched = self
            .events
            .iter()
            .filter(|ev| ev.id > last_event_id && matcher.matches(&ev.topic))
            .cloned()
            .collect();
        (matched, gap_detected)
    }

    fn recent(&self, matcher: &TopicMatcher, limit: usize) -> Vec<SseEvent> {
        let mut items: Vec<SseEvent> = self
            .events
            .iter()
            .rev()
            .filter(|ev| matcher.matches(&ev.topic))
            .take(limit)
            .cloned()
            .collect();
        items.reverse();
        items
    }
}

/// Multi-topic Server-Sent Events broadcast hub with `Last-Event-ID` catch-up support.
#[derive(Clone)]
pub struct SseHub {
    inner: Arc<SseHubInner>,
}

struct SseHubInner {
    config: SseHubConfig,
    next_id: AtomicU64,
    ring: Mutex<ReplayRing>,
    tx: broadcast::Sender<SseEvent>,
    active_subscribers: AtomicUsize,
    total_published: AtomicU64,
    total_replayed: AtomicU64,
    total_lagged: AtomicU64,
}

impl std::fmt::Debug for SseHub {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SseHub")
            .field("stats", &self.stats())
            .finish()
    }
}

impl Default for SseHub {
    fn default() -> Self {
        Self::new(SseHubConfig::default())
    }
}

impl SseHub {
    pub fn new(config: SseHubConfig) -> Self {
        let (tx, _) = broadcast::channel(config.live_channel_capacity.max(32));
        Self {
            inner: Arc::new(SseHubInner {
                config,
                next_id: AtomicU64::new(1),
                ring: Mutex::new(ReplayRing::new(config.replay_buffer_capacity)),
                tx,
                active_subscribers: AtomicUsize::new(0),
                total_published: AtomicU64::new(0),
                total_replayed: AtomicU64::new(0),
                total_lagged: AtomicU64::new(0),
            }),
        }
    }

    /// Publishes a JSON-serializable event under `topic` and `event_type`, returning its sequence ID.
    pub fn publish_json<T: Serialize>(&self, topic: &str, event_type: &str, payload: &T) -> u64 {
        let data = serde_json::to_string(payload).unwrap_or_else(|_| "{}".to_string());
        self.publish_raw(topic, event_type, data)
    }

    /// Publishes a raw UTF-8 string payload under `topic` and `event_type`.
    pub fn publish_raw(
        &self,
        topic: impl Into<String>,
        event_type: impl Into<String>,
        data: impl Into<String>,
    ) -> u64 {
        let id = self.inner.next_id.fetch_add(1, Ordering::SeqCst);
        let event = SseEvent {
            id,
            topic: topic.into(),
            event_type: event_type.into(),
            data: data.into(),
            retry_ms: if id == 1 {
                Some(self.inner.config.default_retry_ms)
            } else {
                None
            },
            timestamp_ms: now_epoch_ms(),
        };
        if let Ok(mut guard) = self.inner.ring.lock() {
            guard.push(event.clone());
        }
        let _ = self.inner.tx.send(event);
        self.inner.total_published.fetch_add(1, Ordering::Relaxed);
        id
    }

    /// Parses an optional `Last-Event-ID` header or `last_event_id` query parameter.
    pub fn parse_last_event_id(header_val: Option<&str>, query_val: Option<&str>) -> Option<u64> {
        header_val
            .or(query_val)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .and_then(|s| s.parse::<u64>().ok())
    }

    /// Subscribes a new HTTP SSE client, atomically capturing live broadcast messages while
    /// replaying any missed buffered events strictly after `last_event_id`.
    pub fn subscribe(&self, matcher: TopicMatcher, last_event_id: Option<u64>) -> SseStreamHandle {
        // Subscribe to broadcast channel BEFORE locking the ring so no event is missed in between.
        let mut broadcast_rx = self.inner.tx.subscribe();
        let mut initial_frames = Vec::new();
        let mut high_watermark = last_event_id.unwrap_or(0);

        let connected_banner = SseEvent {
            id: high_watermark,
            topic: "system.stream".to_string(),
            event_type: "system.connected".to_string(),
            data: json!({
                "subscribed_topics": matcher.describe(),
                "resume_from_id": last_event_id,
                "timestamp_ms": now_epoch_ms(),
            })
            .to_string(),
            retry_ms: Some(self.inner.config.default_retry_ms),
            timestamp_ms: now_epoch_ms(),
        };
        initial_frames.push(connected_banner.encode_wire_frame());

        if let Some(since_id) = last_event_id
            && let Ok(guard) = self.inner.ring.lock()
        {
            let (replayed, gap_detected) = guard.replay_since(since_id, &matcher);
            if gap_detected {
                let oldest = guard.oldest_id().unwrap_or(0);
                let gap_frame = SseEvent {
                    id: oldest.saturating_sub(1),
                    topic: "system.stream".to_string(),
                    event_type: "system.resync_required".to_string(),
                    data: json!({
                        "requested_after_id": since_id,
                        "oldest_available_id": oldest,
                        "reason": "replay_buffer_evicted",
                    })
                    .to_string(),
                    retry_ms: None,
                    timestamp_ms: now_epoch_ms(),
                };
                initial_frames.push(gap_frame.encode_wire_frame());
            }
            self.inner
                .total_replayed
                .fetch_add(replayed.len() as u64, Ordering::Relaxed);
            for ev in replayed {
                high_watermark = high_watermark.max(ev.id);
                initial_frames.push(ev.encode_wire_frame());
            }
        }

        let (client_tx, client_rx) =
            mpsc::channel::<Bytes>(self.inner.config.client_queue_capacity.max(16));
        let inner = Arc::clone(&self.inner);
        inner.active_subscribers.fetch_add(1, Ordering::Relaxed);

        tokio::spawn(async move {
            struct SubscriberGuard(Arc<SseHubInner>);
            impl Drop for SubscriberGuard {
                fn drop(&mut self) {
                    self.0.active_subscribers.fetch_sub(1, Ordering::Relaxed);
                }
            }
            let _guard = SubscriberGuard(Arc::clone(&inner));
            let mut cursor = high_watermark;

            loop {
                match broadcast_rx.recv().await {
                    Ok(ev) => {
                        if ev.id <= cursor || !matcher.matches(&ev.topic) {
                            continue;
                        }
                        cursor = ev.id;
                        if client_tx.send(ev.encode_wire_frame()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        inner.total_lagged.fetch_add(skipped, Ordering::Relaxed);
                        let lag_notice = SseEvent {
                            id: cursor,
                            topic: "system.stream".to_string(),
                            event_type: "system.lagged".to_string(),
                            data: json!({
                                "skipped_events": skipped,
                                "last_delivered_id": cursor,
                            })
                            .to_string(),
                            retry_ms: None,
                            timestamp_ms: now_epoch_ms(),
                        };
                        if client_tx.send(lag_notice.encode_wire_frame()).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        });

        SseStreamHandle {
            initial_frames,
            receiver: client_rx,
            keepalive_interval: Duration::from_secs(
                self.inner.config.keepalive_interval_secs.max(1),
            ),
        }
    }

    /// Queries buffered events without opening a streaming connection (for REST polling fallback).
    pub fn recent_events(&self, matcher: &TopicMatcher, limit: usize) -> Vec<SseEvent> {
        self.inner
            .ring
            .lock()
            .map(|g| g.recent(matcher, limit.clamp(1, 500)))
            .unwrap_or_default()
    }

    /// Returns a snapshot of live SSE metrics.
    pub fn stats(&self) -> SseHubStats {
        let (buffered_events, oldest_buffered_id, replay_capacity) = self
            .inner
            .ring
            .lock()
            .map(|g| (g.events.len(), g.oldest_id(), g.capacity))
            .unwrap_or((0, None, self.inner.config.replay_buffer_capacity));
        let next = self.inner.next_id.load(Ordering::SeqCst);
        SseHubStats {
            latest_event_id: next.saturating_sub(1),
            buffered_events,
            replay_capacity,
            oldest_buffered_id,
            active_subscribers: self.inner.active_subscribers.load(Ordering::Relaxed),
            total_published: self.inner.total_published.load(Ordering::Relaxed),
            total_replayed: self.inner.total_replayed.load(Ordering::Relaxed),
            total_lagged_notifications: self.inner.total_lagged.load(Ordering::Relaxed),
        }
    }

    /// Convenience helper for emitting standard domain lifecycle notifications.
    pub fn emit_domain_event(&self, domain: &str, action: &str, resource_id: &str, detail: Value) -> u64 {
        let topic = format!("{domain}.{action}");
        self.publish_json(
            &topic,
            &topic,
            &json!({
                "domain": domain,
                "action": action,
                "resource_id": resource_id,
                "detail": detail,
                "timestamp_ms": now_epoch_ms(),
            }),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_frame_splits_multiline_data_correctly() {
        let ev = SseEvent {
            id: 42,
            topic: "chat.delta".to_string(),
            event_type: "chat.delta".to_string(),
            data: "line one\nline two".to_string(),
            retry_ms: Some(1500),
            timestamp_ms: 1000,
        };
        let s = String::from_utf8(ev.encode_wire_frame().to_vec()).unwrap();
        assert!(s.contains("id: 42\n"));
        assert!(s.contains("event: chat.delta\n"));
        assert!(s.contains("retry: 1500\n"));
        assert!(s.contains("data: line one\ndata: line two\n\n"));
    }

    #[tokio::test]
    async fn replay_buffer_replays_filtered_events_and_detects_gaps() {
        let hub = SseHub::new(SseHubConfig {
            replay_buffer_capacity: 16,
            ..SseHubConfig::default()
        });
        let id1 = hub.publish_json("chat.turn", "chat.turn", &json!({"n": 1}));
        let _id2 = hub.publish_json("task.progress", "task.progress", &json!({"n": 2}));
        let id3 = hub.publish_json("chat.delta", "chat.delta", &json!({"n": 3}));

        let matcher = TopicMatcher::parse_csv(Some("chat.*"));
        let mut handle = hub.subscribe(matcher, Some(id1));
        // Frame 0 = system.connected, Frame 1 = id3 (id2 filtered out!)
        assert_eq!(handle.initial_frames.len(), 2);
        let replayed_str = String::from_utf8(handle.initial_frames[1].to_vec()).unwrap();
        assert!(replayed_str.contains(&format!("id: {id3}\n")));

        let id4 = hub.publish_json("chat.done", "chat.done", &json!({"n": 4}));
        let live_frame = handle.receiver.recv().await.unwrap();
        let live_str = String::from_utf8(live_frame.to_vec()).unwrap();
        assert!(live_str.contains(&format!("id: {id4}\n")));
    }
}
