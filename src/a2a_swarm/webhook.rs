//! Push notification webhook configuration, HMAC-SHA256 payload signing & constant-time replay
//! verification, retry delivery dispatcher, and dead-letter queue.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;

use hmac::{Hmac, Mac};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use uuid::Uuid;

use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};
use crate::a2a_swarm::jsonrpc::A2aStreamEvent;

type HmacSha256 = Hmac<Sha256>;

/// HTTP header carrying the HMAC-SHA256 signature (`sha256=<64-hex-chars>`).
pub const HEADER_WEBHOOK_SIGNATURE: &str = "x-a2a-signature";

/// HTTP header carrying the webhook emission UNIX timestamp in milliseconds.
pub const HEADER_WEBHOOK_TIMESTAMP: &str = "x-a2a-timestamp";

/// HTTP header carrying the unique webhook delivery UUID for idempotency and replay rejection.
pub const HEADER_WEBHOOK_DELIVERY_ID: &str = "x-a2a-delivery-id";

/// HTTP header carrying an optional client-supplied correlation token (`X-A2A-Notification-Token`).
pub const HEADER_WEBHOOK_TOKEN: &str = "x-a2a-notification-token";

/// Outbound authentication instructions supplied by the client for its webhook receiver endpoint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushNotificationAuthenticationInfo {
    /// Accepted HTTP authentication schemes (e.g., `["Bearer"]` or `["ApiKey"]`).
    pub schemes: Vec<String>,
    /// Optional opaque credential token or key material sent to the webhook receiver.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub credentials: Option<String>,
}

/// Google A2A `PushNotificationConfig` specifying where and how asynchronous task updates are pushed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PushNotificationConfig {
    /// Optional configuration ID (auto-assigned if omitted).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    /// Target HTTP/HTTPS webhook callback URL.
    pub url: String,
    /// Optional opaque client token echoed back in `X-A2A-Notification-Token`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Optional shared HMAC-SHA256 signing secret specific to this webhook registration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hmac_secret: Option<String>,
    /// Optional outbound `Authorization` scheme & credential metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authentication: Option<PushNotificationAuthenticationInfo>,
}

impl PushNotificationConfig {
    /// Constructs a new webhook configuration with an HMAC signing secret.
    pub fn with_hmac(url: impl Into<String>, hmac_secret: impl Into<String>) -> Self {
        Self {
            id: Some(Uuid::new_v4().to_string()),
            url: url.into(),
            token: None,
            hmac_secret: Some(hmac_secret.into()),
            authentication: None,
        }
    }

    /// Validates that `url` is a well-formed `http` or `https` URL.
    pub fn validate(&self) -> A2aResult<()> {
        let parsed = Url::parse(&self.url).map_err(|err| {
            A2aError::InvalidParams(format!("invalid push notification URL `{}`: {err}", self.url))
        })?;
        if !matches!(parsed.scheme(), "http" | "https") {
            return Err(A2aError::InvalidParams(format!(
                "push notification URL must use http or https, got `{}`",
                parsed.scheme()
            )));
        }
        Ok(())
    }
}

/// Task-bound wrapper around [`PushNotificationConfig`] used by `tasks/pushNotification/set|get`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPushNotificationConfig {
    /// Task identifier (`id` in A2A v0.1, `taskId` alias accepted for v0.2+).
    #[serde(alias = "taskId")]
    pub id: String,
    /// Registered webhook configuration.
    pub push_notification_config: PushNotificationConfig,
}

/// Envelope delivered as JSON body to registered push notification webhook receivers.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebhookPayloadEnvelope {
    /// Unique delivery UUID matching `X-A2A-Delivery-Id`.
    pub delivery_id: String,
    /// Emission epoch timestamp in milliseconds matching `X-A2A-Timestamp`.
    pub timestamp_ms: i64,
    /// Originating task ID.
    pub task_id: String,
    /// Streamed status update, artifact delta, or task snapshot.
    pub event: A2aStreamEvent,
}

/// Computes and verifies HMAC-SHA256 signatures over canonical `<timestamp_ms>.<delivery_id>.<body>` inputs.
#[derive(Clone)]
pub struct HmacWebhookSigner {
    secret: Vec<u8>,
}

impl std::fmt::Debug for HmacWebhookSigner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HmacWebhookSigner").finish_non_exhaustive()
    }
}

impl HmacWebhookSigner {
    /// Creates a new HMAC-SHA256 webhook signer from a shared secret.
    pub fn new(secret: impl AsRef<[u8]>) -> Self {
        Self {
            secret: secret.as_ref().to_vec(),
        }
    }

    /// Computes the `sha256=<hex>` header value for `(timestamp_ms, delivery_id, raw_body)`.
    pub fn sign(&self, timestamp_ms: i64, delivery_id: &str, raw_body: &[u8]) -> A2aResult<String> {
        let mut mac = HmacSha256::new_from_slice(&self.secret)
            .map_err(|err| A2aError::Internal(format!("HMAC key initialization failed: {err}")))?;
        mac.update(timestamp_ms.to_string().as_bytes());
        mac.update(b".");
        mac.update(delivery_id.as_bytes());
        mac.update(b".");
        mac.update(raw_body);
        let digest = mac.finalize().into_bytes();
        Ok(format!("sha256={digest:x}"))
    }

    /// Verifies `signature_header` (`sha256=<hex>`) in constant time and enforces a maximum
    /// timestamp tolerance window (`max_skew_ms`) around `now_ms`.
    pub fn verify_at(
        &self,
        signature_header: &str,
        timestamp_header: &str,
        delivery_id: &str,
        raw_body: &[u8],
        now_ms: i64,
        max_skew_ms: i64,
    ) -> A2aResult<()> {
        if delivery_id.trim().is_empty() {
            return Err(A2aError::WebhookVerificationFailed(
                "missing X-A2A-Delivery-Id header".to_owned(),
            ));
        }
        let ts_ms: i64 = timestamp_header.trim().parse().map_err(|_| {
            A2aError::WebhookVerificationFailed(format!(
                "invalid X-A2A-Timestamp `{timestamp_header}`"
            ))
        })?;

        let drift = (now_ms - ts_ms).abs();
        if drift > max_skew_ms.max(0) {
            return Err(A2aError::WebhookVerificationFailed(format!(
                "webhook timestamp drift {drift}ms exceeds max tolerance {max_skew_ms}ms"
            )));
        }

        let hex_sig = signature_header
            .trim()
            .strip_prefix("sha256=")
            .ok_or_else(|| {
                A2aError::WebhookVerificationFailed(
                    "webhook signature must start with `sha256=`".to_owned(),
                )
            })?;
        let sig_bytes = decode_hex(hex_sig).ok_or_else(|| {
            A2aError::WebhookVerificationFailed(
                "webhook signature contains non-hexadecimal characters".to_owned(),
            )
        })?;

        let mut mac = HmacSha256::new_from_slice(&self.secret)
            .map_err(|err| A2aError::Internal(format!("HMAC key initialization failed: {err}")))?;
        mac.update(ts_ms.to_string().as_bytes());
        mac.update(b".");
        mac.update(delivery_id.as_bytes());
        mac.update(b".");
        mac.update(raw_body);
        mac.verify_slice(&sig_bytes).map_err(|_| {
            A2aError::WebhookVerificationFailed("HMAC-SHA256 webhook signature mismatch".to_owned())
        })
    }

    /// Verifies an incoming webhook request against the current system clock with a 5-minute window.
    pub fn verify(
        &self,
        signature_header: &str,
        timestamp_header: &str,
        delivery_id: &str,
        raw_body: &[u8],
    ) -> A2aResult<()> {
        self.verify_at(
            signature_header,
            timestamp_header,
            delivery_id,
            raw_body,
            epoch_ms_now(),
            5 * 60 * 1_000,
        )
    }
}

fn decode_hex(hex: &str) -> Option<Vec<u8>> {
    if !hex.len().is_multiple_of(2) || hex.is_empty() {
        return None;
    }
    let mut out = Vec::with_capacity(hex.len() / 2);
    let bytes = hex.as_bytes();
    let mut idx = 0;
    while idx < bytes.len() {
        let hi = hex_nibble(bytes[idx])?;
        let lo = hex_nibble(bytes[idx + 1])?;
        out.push((hi << 4) | lo);
        idx += 2;
    }
    Some(out)
}

const fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Bounded replay-protection cache tracking recently accepted `X-A2A-Delivery-Id` values.
#[derive(Debug, Default)]
pub struct WebhookReplayGuard {
    capacity: usize,
    order: VecDeque<(String, i64)>,
    seen: HashMap<String, i64>,
}

impl WebhookReplayGuard {
    /// Creates a new replay guard storing up to `capacity` recent delivery IDs.
    pub fn new(capacity: usize) -> Self {
        Self {
            capacity: capacity.max(16),
            order: VecDeque::new(),
            seen: HashMap::new(),
        }
    }

    /// Verifies and records `(delivery_id)` in a single atomic check. Rejects duplicate IDs
    /// still inside `ttl_ms`.
    pub fn check_and_record(&mut self, delivery_id: &str, now_ms: i64, ttl_ms: i64) -> A2aResult<()> {
        while let Some((front_id, expires)) = self.order.front() {
            if *expires <= now_ms || self.seen.len() > self.capacity {
                let expired_id = front_id.clone();
                self.order.pop_front();
                self.seen.remove(&expired_id);
            } else {
                break;
            }
        }
        if let Some(&exp) = self.seen.get(delivery_id)
            && exp > now_ms
        {
            return Err(A2aError::WebhookVerificationFailed(format!(
                "replayed webhook delivery ID `{delivery_id}` rejected"
            )));
        }
        let expires_at = now_ms.saturating_add(ttl_ms.max(1_000));
        self.seen.insert(delivery_id.to_owned(), expires_at);
        self.order.push_back((delivery_id.to_owned(), expires_at));
        Ok(())
    }
}

/// Thread-safe registry mapping `task_id` to its configured [`PushNotificationConfig`].
#[derive(Debug, Clone, Default)]
pub struct WebhookRegistrationStore {
    configs: Arc<RwLock<HashMap<String, PushNotificationConfig>>>,
}

impl WebhookRegistrationStore {
    /// Creates an empty registration store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Validates and stores a [`PushNotificationConfig`] for `task_id`.
    pub fn set(
        &self,
        task_id: impl Into<String>,
        mut config: PushNotificationConfig,
    ) -> A2aResult<TaskPushNotificationConfig> {
        config.validate()?;
        if config.id.is_none() {
            config.id = Some(Uuid::new_v4().to_string());
        }
        let tid = task_id.into();
        let mut guard = self
            .configs
            .write()
            .map_err(|_| A2aError::Storage("webhook store lock poisoned".to_owned()))?;
        guard.insert(tid.clone(), config.clone());
        Ok(TaskPushNotificationConfig {
            id: tid,
            push_notification_config: config,
        })
    }

    /// Fetches the registered [`PushNotificationConfig`] for `task_id`.
    pub fn get(&self, task_id: &str) -> A2aResult<Option<TaskPushNotificationConfig>> {
        let guard = self
            .configs
            .read()
            .map_err(|_| A2aError::Storage("webhook store lock poisoned".to_owned()))?;
        Ok(guard
            .get(task_id)
            .cloned()
            .map(|cfg| TaskPushNotificationConfig {
                id: task_id.to_owned(),
                push_notification_config: cfg,
            }))
    }

    /// Removes a webhook registration for `task_id`, returning `true` if one existed.
    pub fn remove(&self, task_id: &str) -> A2aResult<bool> {
        let mut guard = self
            .configs
            .write()
            .map_err(|_| A2aError::Storage("webhook store lock poisoned".to_owned()))?;
        Ok(guard.remove(task_id).is_some())
    }
}

/// Record of a webhook delivery that exhausted all retry attempts.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DeadLetterWebhookEvent {
    /// Delivery identifier.
    pub delivery_id: String,
    /// Target webhook URL.
    pub target_url: String,
    /// Task identifier.
    pub task_id: String,
    /// Number of attempts executed.
    pub attempts: usize,
    /// Final transport or HTTP status error message.
    pub last_error: String,
    /// Timestamp when moved to dead-letter queue.
    pub failed_at_ms: i64,
}

/// Retry and timeout tuning for [`WebhookDispatcher`].
#[derive(Debug, Clone)]
pub struct WebhookDispatcherConfig {
    /// Fallback server-wide HMAC signing secret when a registration omits its own `hmac_secret`.
    pub default_hmac_secret: Option<Vec<u8>>,
    /// Maximum delivery attempts per event (1 = no retries).
    pub max_attempts: usize,
    /// Initial retry delay in milliseconds (doubles on each retry).
    pub base_backoff_ms: u64,
    /// Per-attempt HTTP request timeout.
    pub request_timeout: Duration,
    /// Maximum dead-letter records retained in memory.
    pub max_dead_letters: usize,
}

impl Default for WebhookDispatcherConfig {
    fn default() -> Self {
        Self {
            default_hmac_secret: None,
            max_attempts: 3,
            base_backoff_ms: 40,
            request_timeout: Duration::from_secs(5),
            max_dead_letters: 256,
        }
    }
}

/// Asynchronous HTTP webhook dispatcher with HMAC-SHA256 signing, exponential backoff retries,
/// and dead-letter inspection.
#[derive(Debug, Clone)]
pub struct WebhookDispatcher {
    http: Client,
    registrations: WebhookRegistrationStore,
    config: WebhookDispatcherConfig,
    dead_letters: Arc<Mutex<VecDeque<DeadLetterWebhookEvent>>>,
}

impl WebhookDispatcher {
    /// Creates a new [`WebhookDispatcher`] sharing `registrations`.
    pub fn new(
        registrations: WebhookRegistrationStore,
        config: WebhookDispatcherConfig,
    ) -> A2aResult<Self> {
        let http = Client::builder()
            .timeout(config.request_timeout)
            .build()
            .map_err(|err| A2aError::Transport(format!("webhook HTTP client build failed: {err}")))?;
        Ok(Self {
            http,
            registrations,
            config,
            dead_letters: Arc::new(Mutex::new(VecDeque::new())),
        })
    }

    /// Reference to the underlying [`WebhookRegistrationStore`].
    pub fn registrations(&self) -> &WebhookRegistrationStore {
        &self.registrations
    }

    /// Snapshots any dead-lettered webhook deliveries.
    pub fn dead_letters(&self) -> Vec<DeadLetterWebhookEvent> {
        self.dead_letters
            .lock()
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    /// Dispatches `event` to the task's registered webhook URL if one is configured.
    /// Returns `Ok(true)` if delivered, `Ok(false)` if no webhook is registered for the task,
    /// or records a dead-letter entry and returns `Err` after exhausting retries.
    pub async fn notify_event(&self, event: &A2aStreamEvent) -> A2aResult<bool> {
        let task_id = event.task_id();
        let Some(reg) = self.registrations.get(task_id)? else {
            return Ok(false);
        };
        let cfg = reg.push_notification_config;
        let delivery_id = Uuid::new_v4().to_string();
        let timestamp_ms = epoch_ms_now();
        let envelope = WebhookPayloadEnvelope {
            delivery_id: delivery_id.clone(),
            timestamp_ms,
            task_id: task_id.to_owned(),
            event: event.clone(),
        };
        let raw_body = serde_json::to_vec(&envelope)?;

        let secret_bytes = cfg
            .hmac_secret
            .as_ref()
            .map(|s| s.as_bytes().to_vec())
            .or_else(|| self.config.default_hmac_secret.clone());

        let signature = match secret_bytes {
            Some(sec) => Some(HmacWebhookSigner::new(sec).sign(
                timestamp_ms,
                &delivery_id,
                &raw_body,
            )?),
            None => None,
        };

        let attempts = self.config.max_attempts.max(1);
        let mut last_err = String::new();

        for attempt in 0..attempts {
            if attempt > 0 {
                let delay = self
                    .config
                    .base_backoff_ms
                    .saturating_mul(1_u64 << (attempt.min(6) - 1));
                tokio::time::sleep(Duration::from_millis(delay)).await;
            }

            let mut req = self
                .http
                .post(&cfg.url)
                .header("content-type", "application/json")
                .header(HEADER_WEBHOOK_DELIVERY_ID, &delivery_id)
                .header(HEADER_WEBHOOK_TIMESTAMP, timestamp_ms.to_string());

            if let Some(sig) = &signature {
                req = req.header(HEADER_WEBHOOK_SIGNATURE, sig);
            }
            if let Some(tok) = &cfg.token {
                req = req.header(HEADER_WEBHOOK_TOKEN, tok);
            }
            if let Some(auth_info) = &cfg.authentication
                && let Some(creds) = &auth_info.credentials
            {
                let scheme = auth_info
                    .schemes
                    .first()
                    .map_or("Bearer", String::as_str);
                req = req.header("authorization", format!("{scheme} {creds}"));
            }

            match req.body(raw_body.clone()).send().await {
                Ok(resp) if resp.status().is_success() => return Ok(true),
                Ok(resp) => {
                    last_err = format!("HTTP status {}", resp.status());
                    if resp.status().is_client_error() && resp.status().as_u16() != 429 {
                        break;
                    }
                }
                Err(err) => {
                    last_err = err.to_string();
                }
            }
        }

        if let Ok(mut dlq) = self.dead_letters.lock() {
            while dlq.len() >= self.config.max_dead_letters.max(1) {
                dlq.pop_front();
            }
            dlq.push_back(DeadLetterWebhookEvent {
                delivery_id,
                target_url: cfg.url.clone(),
                task_id: task_id.to_owned(),
                attempts,
                last_error: last_err.clone(),
                failed_at_ms: epoch_ms_now(),
            });
        }

        Err(A2aError::Transport(format!(
            "webhook delivery to `{}` failed after {attempts} attempts: {last_err}",
            cfg.url
        )))
    }
}
