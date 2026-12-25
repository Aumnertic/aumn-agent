//! Request cancellation registry, monotonic progress notification emitter,
//! outbound session packet channel, and RFC-5424 MCP structured logging filter.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::Mutex as StdMutex;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::mcp_hub::protocol::{
    JsonRpcNotification, JsonRpcRequest, JsonRpcResponse, ProgressToken, RequestId, now_epoch_ms,
};

/// RFC-5424 syslog severity levels supported by MCP `logging/setLevel` and
/// `notifications/message`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LoggingLevel {
    Debug = 0,
    Info = 1,
    Notice = 2,
    Warning = 3,
    Error = 4,
    Critical = 5,
    Alert = 6,
    Emergency = 7,
}

impl LoggingLevel {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Debug => "debug",
            Self::Info => "info",
            Self::Notice => "notice",
            Self::Warning => "warning",
            Self::Error => "error",
            Self::Critical => "critical",
            Self::Alert => "alert",
            Self::Emergency => "emergency",
        }
    }

    pub fn allows(self, event_level: Self) -> bool {
        event_level >= self
    }
}

/// Parameters for `logging/setLevel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SetLevelParams {
    pub level: LoggingLevel,
}

/// Parameters emitted inside `notifications/message`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LoggingMessageParams {
    pub level: LoggingLevel,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logger: Option<String>,
    pub data: Value,
}

/// Parameters received or emitted inside `notifications/cancelled`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CancelledNotificationParams {
    pub request_id: RequestId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// Parameters received or emitted inside `notifications/progress`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProgressNotificationParams {
    pub progress_token: ProgressToken,
    pub progress: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub total: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// Outbound wire packet queued onto a session's transport writer (stdio or SSE).
#[derive(Debug, Clone)]
pub enum ServerOutboundPacket {
    Response(JsonRpcResponse),
    Notification(JsonRpcNotification),
    ServerRequest(JsonRpcRequest),
}

impl ServerOutboundPacket {
    pub fn to_json_string(&self) -> Result<String, serde_json::Error> {
        match self {
            Self::Response(resp) => serde_json::to_string(resp),
            Self::Notification(notif) => serde_json::to_string(notif),
            Self::ServerRequest(req) => serde_json::to_string(req),
        }
    }

    pub fn sse_event_type(&self) -> &'static str {
        "message"
    }
}

/// Cloneable sink used by tool handlers, progress reporters, subscription
/// broadcasters, and the sampling broker to push packets to a connected client.
#[derive(Clone, Debug)]
pub struct OutboundPacketSink {
    tx: mpsc::Sender<ServerOutboundPacket>,
    dropped_counter: Arc<AtomicU64>,
}

impl OutboundPacketSink {
    pub fn channel(capacity: usize) -> (Self, mpsc::Receiver<ServerOutboundPacket>) {
        let (tx, rx) = mpsc::channel(capacity.max(16));
        (
            Self {
                tx,
                dropped_counter: Arc::new(AtomicU64::new(0)),
            },
            rx,
        )
    }

    pub async fn send(&self, packet: ServerOutboundPacket) -> bool {
        if self.tx.send(packet).await.is_err() {
            self.dropped_counter.fetch_add(1, Ordering::Relaxed);
            false
        } else {
            true
        }
    }

    pub fn try_send(&self, packet: ServerOutboundPacket) -> bool {
        if self.tx.try_send(packet).is_err() {
            self.dropped_counter.fetch_add(1, Ordering::Relaxed);
            false
        } else {
            true
        }
    }

    pub fn try_notify(&self, method: &str, params: Option<Value>) -> bool {
        self.try_send(ServerOutboundPacket::Notification(
            JsonRpcNotification::new(method, params),
        ))
    }

    pub async fn notify(&self, method: &str, params: Option<Value>) -> bool {
        self.send(ServerOutboundPacket::Notification(
            JsonRpcNotification::new(method, params),
        ))
        .await
    }

    pub fn dropped_packets(&self) -> u64 {
        self.dropped_counter.load(Ordering::Relaxed)
    }
}

#[derive(Debug)]
struct ProgressState {
    last_progress: Option<f64>,
    last_sent_at_ms: i64,
    emitted_count: u64,
}

/// Monotonic, rate-throttled progress emitter bound to a single request's
/// `ProgressToken`. Per the MCP specification, `progress` values MUST increase
/// across consecutive notifications for a given token.
#[derive(Clone, Debug)]
pub struct ProgressSender {
    token: ProgressToken,
    sink: OutboundPacketSink,
    min_interval_ms: i64,
    state: Arc<StdMutex<ProgressState>>,
}

impl ProgressSender {
    pub fn new(token: ProgressToken, sink: OutboundPacketSink, min_interval_ms: i64) -> Self {
        Self {
            token,
            sink,
            min_interval_ms: min_interval_ms.max(0),
            state: Arc::new(StdMutex::new(ProgressState {
                last_progress: None,
                last_sent_at_ms: 0,
                emitted_count: 0,
            })),
        }
    }

    pub fn token(&self) -> &ProgressToken {
        &self.token
    }

    /// Emits `notifications/progress` if `progress` is strictly finite, strictly
    /// greater than any previous progress value on this token, and passes the
    /// minimum throttle window (unless `force` is true or completion is reached).
    pub fn report(
        &self,
        progress: f64,
        total: Option<f64>,
        message: Option<String>,
        force: bool,
    ) -> Result<bool, String> {
        if !progress.is_finite() || progress < 0.0 {
            return Err("progress value must be a finite non-negative number".to_owned());
        }
        if let Some(t) = total
            && (!t.is_finite() || t < 0.0)
        {
            return Err("progress total must be a finite non-negative number".to_owned());
        }

        let now = now_epoch_ms();
        let is_complete = total.is_some_and(|t| t > 0.0 && progress >= t);

        {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(prev) = guard.last_progress
                && progress <= prev
            {
                return Err(format!(
                    "non-monotonic progress rejected: {progress} <= previous {prev}"
                ));
            }
            if !force
                && !is_complete
                && guard.emitted_count > 0
                && (now - guard.last_sent_at_ms) < self.min_interval_ms
            {
                return Ok(false);
            }
            guard.last_progress = Some(progress);
            guard.last_sent_at_ms = now;
            guard.emitted_count += 1;
        }

        let payload = ProgressNotificationParams {
            progress_token: self.token.clone(),
            progress,
            total,
            message,
        };
        let value = serde_json::to_value(payload).unwrap_or_else(|_| json!({}));
        Ok(self.sink.try_notify("notifications/progress", Some(value)))
    }

    pub fn emitted_count(&self) -> u64 {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .emitted_count
    }
}

#[derive(Debug, Clone)]
struct ActiveRequestEntry {
    session_id: String,
    request_id: RequestId,
    method: String,
    started_at_ms: i64,
    token: CancellationToken,
    cancel_reason: Option<String>,
}

#[derive(Debug, Clone)]
struct EarlyCancelTombstone {
    cancelled_at_ms: i64,
    reason: Option<String>,
}

#[derive(Debug, Default)]
struct InFlightInner {
    active: BTreeMap<(String, String), ActiveRequestEntry>,
    tombstones: BTreeMap<(String, String), EarlyCancelTombstone>,
}

/// Snapshot metadata for an active in-flight MCP request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InFlightSnapshot {
    pub session_id: String,
    pub request_id: RequestId,
    pub method: String,
    pub started_at_ms: i64,
    pub is_cancelled: bool,
    pub cancel_reason: Option<String>,
}

/// RAII guard that automatically removes an in-flight request entry when the
/// request handler finishes or drops.
pub struct InFlightGuard {
    registry: InFlightRegistry,
    key: (String, String),
    token: CancellationToken,
}

impl InFlightGuard {
    pub fn cancellation_token(&self) -> CancellationToken {
        self.token.clone()
    }

    pub fn is_cancelled(&self) -> bool {
        self.token.is_cancelled()
    }

    pub fn cancel_reason(&self) -> Option<String> {
        self.registry.cancel_reason(&self.key.0, &self.key.1)
    }
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let mut guard = self
            .registry
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.active.remove(&self.key);
    }
}

/// Thread-safe registry tracking all in-flight client->server requests so
/// `notifications/cancelled` (including out-of-order early cancellations) and
/// session disconnects immediately signal the corresponding `CancellationToken`.
#[derive(Clone, Debug)]
pub struct InFlightRegistry {
    inner: Arc<StdMutex<InFlightInner>>,
    tombstone_ttl_ms: i64,
}

impl Default for InFlightRegistry {
    fn default() -> Self {
        Self::new(15_000)
    }
}

impl InFlightRegistry {
    pub fn new(tombstone_ttl_ms: i64) -> Self {
        Self {
            inner: Arc::new(StdMutex::new(InFlightInner::default())),
            tombstone_ttl_ms: tombstone_ttl_ms.max(1_000),
        }
    }

    /// Registers a newly started request. If an early `notifications/cancelled`
    /// already arrived for `(session_id, request_id)`, the returned token is
    /// pre-cancelled immediately.
    pub fn register(
        &self,
        session_id: &str,
        request_id: RequestId,
        method: &str,
    ) -> Result<InFlightGuard, String> {
        let now = now_epoch_ms();
        let req_key = request_id.as_key();
        let composite = (session_id.to_owned(), req_key);
        let token = CancellationToken::new();

        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.gc_expired_tombstones_locked(&mut guard, now);

        if guard.active.contains_key(&composite) {
            return Err(format!(
                "duplicate in-flight request ID `{request_id}` on session `{session_id}`"
            ));
        }

        let mut cancel_reason = None;
        if let Some(tombstone) = guard.tombstones.remove(&composite)
            && (now - tombstone.cancelled_at_ms) <= self.tombstone_ttl_ms
        {
            token.cancel();
            cancel_reason = tombstone.reason;
        }

        guard.active.insert(
            composite.clone(),
            ActiveRequestEntry {
                session_id: session_id.to_owned(),
                request_id,
                method: method.to_owned(),
                started_at_ms: now,
                token: token.clone(),
                cancel_reason,
            },
        );

        Ok(InFlightGuard {
            registry: self.clone(),
            key: composite,
            token,
        })
    }

    /// Cancels an active request on `session_id` or records an early-cancel
    /// tombstone if the request frame has not yet entered `register()`.
    /// Per MCP spec, `initialize` requests MUST NOT be cancelled.
    pub fn cancel_request(
        &self,
        session_id: &str,
        request_id: &RequestId,
        reason: Option<String>,
    ) -> bool {
        let now = now_epoch_ms();
        let composite = (session_id.to_owned(), request_id.as_key());
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.gc_expired_tombstones_locked(&mut guard, now);

        if let Some(entry) = guard.active.get_mut(&composite) {
            if entry.method == "initialize" {
                return false;
            }
            entry.cancel_reason = reason;
            entry.token.cancel();
            true
        } else {
            guard.tombstones.insert(
                composite,
                EarlyCancelTombstone {
                    cancelled_at_ms: now,
                    reason,
                },
            );
            false
        }
    }

    /// Cancels all active requests belonging to `session_id` (e.g. on
    /// `DELETE /mcp` or broken stdio pipe).
    pub fn cancel_all_for_session(&self, session_id: &str, reason: &str) -> usize {
        let mut guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut count = 0usize;
        for ((sess, _), entry) in &mut guard.active {
            if sess == session_id && !entry.token.is_cancelled() {
                entry.cancel_reason = Some(reason.to_owned());
                entry.token.cancel();
                count += 1;
            }
        }
        guard.tombstones.retain(|(sess, _), _| sess != session_id);
        count
    }

    pub fn active_count_for_session(&self, session_id: &str) -> usize {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .active
            .keys()
            .filter(|(sess, _)| sess == session_id)
            .count()
    }

    pub fn list_active(&self) -> Vec<InFlightSnapshot> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .active
            .values()
            .map(|entry| InFlightSnapshot {
                session_id: entry.session_id.clone(),
                request_id: entry.request_id.clone(),
                method: entry.method.clone(),
                started_at_ms: entry.started_at_ms,
                is_cancelled: entry.token.is_cancelled(),
                cancel_reason: entry.cancel_reason.clone(),
            })
            .collect()
    }

    fn cancel_reason(&self, session_id: &str, req_key: &str) -> Option<String> {
        let guard = self
            .inner
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard
            .active
            .get(&(session_id.to_owned(), req_key.to_owned()))
            .and_then(|e| e.cancel_reason.clone())
    }

    fn gc_expired_tombstones_locked(&self, inner: &mut InFlightInner, now: i64) {
        if inner.tombstones.len() > 64 {
            let ttl = self.tombstone_ttl_ms;
            inner
                .tombstones
                .retain(|_, tomb| (now - tomb.cancelled_at_ms) <= ttl);
        }
    }
}

/// Structured MCP logger filtering events against a session's configured
/// `LoggingLevel` and emitting `notifications/message`.
#[derive(Clone, Debug)]
pub struct SessionStructuredLogger {
    min_level: Arc<StdMutex<LoggingLevel>>,
    sink: OutboundPacketSink,
}

impl SessionStructuredLogger {
    pub fn new(initial_level: LoggingLevel, sink: OutboundPacketSink) -> Self {
        Self {
            min_level: Arc::new(StdMutex::new(initial_level)),
            sink,
        }
    }

    pub fn set_level(&self, level: LoggingLevel) {
        let mut guard = self
            .min_level
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *guard = level;
    }

    pub fn current_level(&self) -> LoggingLevel {
        *self
            .min_level
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn emit(&self, level: LoggingLevel, logger: Option<&str>, data: Value) -> bool {
        if !self.current_level().allows(level) {
            return false;
        }
        let params = LoggingMessageParams {
            level,
            logger: logger.map(str::to_owned),
            data,
        };
        let encoded = serde_json::to_value(params).unwrap_or_else(|_| json!({}));
        self.sink.try_notify("notifications/message", Some(encoded))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn monotonic_progress_and_out_of_order_cancellation() {
        let (sink, mut rx) = OutboundPacketSink::channel(32);
        let reporter = ProgressSender::new(ProgressToken::String("tok-1".into()), sink, 0);
        assert!(
            reporter
                .report(25.0, Some(100.0), Some("quarter".into()), true)
                .unwrap()
        );
        assert!(reporter.report(20.0, Some(100.0), None, true).is_err());
        assert!(
            reporter
                .report(100.0, Some(100.0), Some("done".into()), true)
                .unwrap()
        );
        assert_eq!(reporter.emitted_count(), 2);
        assert!(matches!(
            rx.recv().await.unwrap(),
            ServerOutboundPacket::Notification(_)
        ));

        let registry = InFlightRegistry::new(10_000);
        // Out-of-order cancel arrives before request registration:
        assert!(!registry.cancel_request(
            "sess-a",
            &RequestId::Number(99),
            Some("user aborted".into())
        ));
        let guard = registry
            .register("sess-a", RequestId::Number(99), "tools/call")
            .unwrap();
        assert!(guard.is_cancelled());
        assert_eq!(guard.cancel_reason().as_deref(), Some("user aborted"));
    }
}
