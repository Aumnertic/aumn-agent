//! Async SLO & FinOps Alert Webhook Dispatcher (`AlertWebhookDispatcher`).
//!
//! Dispatches `SloBurnAlertEvent` and `BurnAnomalyAlert` notifications to configured
//! webhook destinations (Generic JSON, Slack Block Kit, and PagerDuty Events API v2),
//! signing request bodies with `HMAC-SHA256` (`X-Aumn-Signature-256: sha256=<hex>`),
//! enforcing fingerprint deduplication/cooldown suppression windows, and retrying
//! transient HTTP `429` / `5xx` errors with exponential backoff.

use std::collections::BTreeMap;
use std::fmt;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hmac::{Hmac, Mac};
use reqwest::header::{CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::Sha256;

use crate::observability::burn_anomaly::{AnomalySeverity, BurnAnomalyAlert};
use crate::observability::ids::{encode_lower_hex, now_unix_ms};
use crate::observability::slo_alerting::{SloAlertSeverity, SloAlertState, SloBurnAlertEvent};

type HmacSha256 = Hmac<Sha256>;

pub const HEADER_WEBHOOK_SIGNATURE: &str = "x-aumn-signature-256";
pub const HEADER_WEBHOOK_TIMESTAMP: &str = "x-aumn-timestamp-ms";
pub const HEADER_WEBHOOK_EVENT_ID: &str = "x-aumn-alert-fingerprint";

/// Payload schema formatted for an outbound alert webhook target.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum WebhookPayloadFormat {
    #[default]
    GenericJson,
    SlackBlockKit,
    PagerDutyEventsV2 {
        routing_key: String,
    },
}

/// Configured webhook target endpoint with optional HMAC signing secret and cooldown suppression.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WebhookTargetConfig {
    pub target_id: String,
    pub url: String,
    pub format: WebhookPayloadFormat,
    pub hmac_secret: Option<String>,
    pub custom_headers: BTreeMap<String, String>,
    /// Cooldown window in milliseconds suppressing duplicate alerts with the same `(fingerprint, state)` (default 300s).
    pub cooldown_ms: u64,
    pub timeout_ms: u64,
    pub max_retries: u32,
    pub initial_backoff_ms: u64,
}

impl WebhookTargetConfig {
    pub fn generic_signed(
        target_id: impl Into<String>,
        url: impl Into<String>,
        hmac_secret: Option<String>,
    ) -> Self {
        Self {
            target_id: target_id.into(),
            url: url.into(),
            format: WebhookPayloadFormat::GenericJson,
            hmac_secret,
            custom_headers: BTreeMap::new(),
            cooldown_ms: 300_000,
            timeout_ms: 5_000,
            max_retries: 3,
            initial_backoff_ms: 150,
        }
    }

    pub fn slack(target_id: impl Into<String>, webhook_url: impl Into<String>) -> Self {
        let mut cfg = Self::generic_signed(target_id, webhook_url, None);
        cfg.format = WebhookPayloadFormat::SlackBlockKit;
        cfg
    }

    pub fn pagerduty(
        target_id: impl Into<String>,
        events_url: impl Into<String>,
        routing_key: impl Into<String>,
    ) -> Self {
        let mut cfg = Self::generic_signed(target_id, events_url, None);
        cfg.format = WebhookPayloadFormat::PagerDutyEventsV2 {
            routing_key: routing_key.into(),
        };
        cfg
    }
}

/// Normalized alert envelope unifying SLO error-budget burn alerts and FinOps cost anomalies.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct UnifiedAlertNotification {
    pub fingerprint: String,
    pub source: String,
    pub severity: String,
    pub is_resolved: bool,
    pub title: String,
    pub summary: String,
    pub timestamp_unix_nano: u64,
    pub details: Value,
}

impl UnifiedAlertNotification {
    pub fn from_slo_event(ev: &SloBurnAlertEvent) -> Self {
        let (severity, is_resolved) = match ev.state {
            SloAlertState::Firing(sev) => (sev.as_str().to_owned(), false),
            SloAlertState::Resolved => ("info".to_owned(), true),
            SloAlertState::Healthy => ("info".to_owned(), false),
        };
        Self {
            fingerprint: format!("slo:{}", ev.slo_id),
            source: "slo_burn_engine".to_owned(),
            severity,
            is_resolved,
            title: format!("SLO Alert: {}", ev.display_name),
            summary: ev.summary.clone(),
            timestamp_unix_nano: ev.timestamp_unix_nano,
            details: json!({
                "slo_id": ev.slo_id,
                "observed_sli": ev.observed_sli,
                "target_objective": ev.target_objective,
                "long_window_burn_rate": ev.long_window_burn_rate,
                "short_window_burn_rate": ev.short_window_burn_rate,
                "error_budget_remaining_ratio": ev.error_budget_remaining_ratio,
            }),
        }
    }

    pub fn from_finops_anomaly(alert: &BurnAnomalyAlert) -> Self {
        let sev = match alert.severity {
            AnomalySeverity::Critical => SloAlertSeverity::CriticalPage.as_str(),
            AnomalySeverity::High => SloAlertSeverity::HighTicket.as_str(),
            AnomalySeverity::Elevated | AnomalySeverity::Normal => SloAlertSeverity::Warning.as_str(),
        };
        Self {
            fingerprint: format!("finops:{}", alert.stream_key),
            source: "finops_burn_detector".to_owned(),
            severity: sev.to_owned(),
            is_resolved: false,
            title: format!("FinOps Spend Anomaly: {}", alert.stream_key),
            summary: alert.summary.clone(),
            timestamp_unix_nano: alert.timestamp_unix_nano,
            details: json!({
                "stream_key": alert.stream_key,
                "z_score": alert.z_score,
                "ewma_ratio": alert.ewma_ratio,
                "cusum_score": alert.cusum_score,
                "observed_rate_nano_usd_per_min": alert.observed_rate_nano_usd_per_min,
            }),
        }
    }

    /// Render wire JSON matching the target's `WebhookPayloadFormat`.
    pub fn render_payload(&self, format: &WebhookPayloadFormat) -> Value {
        match format {
            WebhookPayloadFormat::GenericJson => json!({
                "fingerprint": self.fingerprint,
                "source": self.source,
                "severity": self.severity,
                "status": if self.is_resolved { "resolved" } else { "firing" },
                "title": self.title,
                "summary": self.summary,
                "timestamp_unix_nano": self.timestamp_unix_nano,
                "details": self.details,
            }),
            WebhookPayloadFormat::SlackBlockKit => {
                let badge = if self.is_resolved {
                    "[RESOLVED]"
                } else {
                    match self.severity.as_str() {
                        "critical" => "[CRITICAL]",
                        "high" => "[HIGH]",
                        _ => "[WARN]",
                    }
                };
                json!({
                    "text": format!("{badge} {}: {}", self.title, self.summary),
                    "blocks": [
                        {
                            "type": "header",
                            "text": { "type": "plain_text", "text": format!("{badge} {}", self.title) }
                        },
                        {
                            "type": "section",
                            "text": { "type": "mrkdwn", "text": format!("*Summary:* {}\n*Fingerprint:* `{}`", self.summary, self.fingerprint) }
                        }
                    ]
                })
            }
            WebhookPayloadFormat::PagerDutyEventsV2 { routing_key } => {
                let event_action = if self.is_resolved { "resolve" } else { "trigger" };
                let pd_sev = match self.severity.as_str() {
                    "critical" => "critical",
                    "high" => "error",
                    "warning" => "warning",
                    _ => "info",
                };
                json!({
                    "routing_key": routing_key,
                    "dedup_key": self.fingerprint,
                    "event_action": event_action,
                    "payload": {
                        "summary": self.summary,
                        "source": self.source,
                        "severity": pd_sev,
                        "custom_details": self.details,
                    }
                })
            }
        }
    }
}

/// Compute `sha256=<hex>` HMAC-SHA256 webhook signature over `<timestamp_ms>.<raw_body_bytes>`.
pub fn compute_webhook_hmac_signature(
    secret: &str,
    timestamp_ms: u64,
    body_bytes: &[u8],
) -> String {
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts arbitrary key length");
    mac.update(timestamp_ms.to_string().as_bytes());
    mac.update(b".");
    mac.update(body_bytes);
    let tag = mac.finalize().into_bytes();
    format!("sha256={}", encode_lower_hex(&tag))
}

/// Verify an inbound `sha256=<hex>` webhook signature in constant time using `hmac::Mac::verify_slice`.
pub fn verify_webhook_hmac_signature(
    secret: &str,
    timestamp_ms: u64,
    body_bytes: &[u8],
    signature_header: &str,
) -> bool {
    let Some(hex_part) = signature_header.strip_prefix("sha256=") else {
        return false;
    };
    if hex_part.len() != 64 {
        return false;
    }
    let mut expected_bytes = [0u8; 32];
    if crate::observability::ids::decode_hex_into(hex_part, &mut expected_bytes, false).is_err() {
        return false;
    }
    let mut mac =
        HmacSha256::new_from_slice(secret.as_bytes()).expect("HMAC accepts arbitrary key length");
    mac.update(timestamp_ms.to_string().as_bytes());
    mac.update(b".");
    mac.update(body_bytes);
    mac.verify_slice(&expected_bytes).is_ok()
}

/// Operational delivery counters for `AlertWebhookDispatcher`.
#[derive(Debug, Default)]
pub struct WebhookDispatchStats {
    pub dispatched_ok: AtomicU64,
    pub suppressed_cooldown: AtomicU64,
    pub failed_deliveries: AtomicU64,
    pub retry_attempts: AtomicU64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct WebhookDispatchStatsSnapshot {
    pub dispatched_ok: u64,
    pub suppressed_cooldown: u64,
    pub failed_deliveries: u64,
    pub retry_attempts: u64,
}

/// Thread-safe Async Alert Webhook Dispatcher with cooldown deduplication & HMAC-SHA256 signing.
#[derive(Clone)]
pub struct AlertWebhookDispatcher {
    targets: Arc<Mutex<Vec<WebhookTargetConfig>>>,
    /// Keyed by `(target_id, fingerprint, is_resolved) -> last_sent_ms`
    cooldown_table: Arc<Mutex<BTreeMap<(String, String, bool), u64>>>,
    client: reqwest::Client,
    stats: Arc<WebhookDispatchStats>,
}

impl fmt::Debug for AlertWebhookDispatcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AlertWebhookDispatcher")
            .field("stats", &self.stats_snapshot())
            .finish()
    }
}

impl Default for AlertWebhookDispatcher {
    fn default() -> Self {
        Self::new()
    }
}

impl AlertWebhookDispatcher {
    pub fn new() -> Self {
        let client = reqwest::Client::builder()
            .timeout(Duration::from_secs(10))
            .build()
            .unwrap_or_default();
        Self {
            targets: Arc::new(Mutex::new(Vec::new())),
            cooldown_table: Arc::new(Mutex::new(BTreeMap::new())),
            client,
            stats: Arc::new(WebhookDispatchStats::default()),
        }
    }

    pub fn add_target(&self, target: WebhookTargetConfig) {
        let mut guard = self.targets.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|t| t.target_id != target.target_id);
        guard.push(target);
    }

    pub fn stats_snapshot(&self) -> WebhookDispatchStatsSnapshot {
        WebhookDispatchStatsSnapshot {
            dispatched_ok: self.stats.dispatched_ok.load(Ordering::Relaxed),
            suppressed_cooldown: self.stats.suppressed_cooldown.load(Ordering::Relaxed),
            failed_deliveries: self.stats.failed_deliveries.load(Ordering::Relaxed),
            retry_attempts: self.stats.retry_attempts.load(Ordering::Relaxed),
        }
    }

    /// Dispatch a `UnifiedAlertNotification` across all registered targets, returning `(delivered, suppressed, failed)`.
    pub async fn dispatch_at(
        &self,
        notification: &UnifiedAlertNotification,
        now_ms: u64,
    ) -> (usize, usize, usize) {
        let targets = self
            .targets
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut delivered = 0usize;
        let mut suppressed = 0usize;
        let mut failed = 0usize;

        for target in targets {
            if self.should_suppress(&target, notification, now_ms) {
                suppressed += 1;
                self.stats
                    .suppressed_cooldown
                    .fetch_add(1, Ordering::Relaxed);
                continue;
            }

            match self.deliver_to_target(&target, notification, now_ms).await {
                Ok(()) => {
                    delivered += 1;
                    self.record_sent(&target, notification, now_ms);
                    self.stats.dispatched_ok.fetch_add(1, Ordering::Relaxed);
                }
                Err(_) => {
                    failed += 1;
                    self.stats.failed_deliveries.fetch_add(1, Ordering::Relaxed);
                }
            }
        }
        (delivered, suppressed, failed)
    }

    pub async fn dispatch(&self, notification: &UnifiedAlertNotification) -> (usize, usize, usize) {
        self.dispatch_at(notification, now_unix_ms()).await
    }

    fn should_suppress(
        &self,
        target: &WebhookTargetConfig,
        n: &UnifiedAlertNotification,
        now_ms: u64,
    ) -> bool {
        if target.cooldown_ms == 0 {
            return false;
        }
        let guard = self
            .cooldown_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let key = (target.target_id.clone(), n.fingerprint.clone(), n.is_resolved);
        if let Some(&last_ms) = guard.get(&key) {
            now_ms.saturating_sub(last_ms) < target.cooldown_ms
        } else {
            false
        }
    }

    fn record_sent(
        &self,
        target: &WebhookTargetConfig,
        n: &UnifiedAlertNotification,
        now_ms: u64,
    ) {
        let mut guard = self
            .cooldown_table
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        // If alert resolved, clear prior firing cooldown entry so a future recurrence fires immediately!
        if n.is_resolved {
            guard.remove(&(target.target_id.clone(), n.fingerprint.clone(), false));
        } else {
            guard.remove(&(target.target_id.clone(), n.fingerprint.clone(), true));
        }
        guard.insert(
            (target.target_id.clone(), n.fingerprint.clone(), n.is_resolved),
            now_ms,
        );
    }

    async fn deliver_to_target(
        &self,
        target: &WebhookTargetConfig,
        notification: &UnifiedAlertNotification,
        now_ms: u64,
    ) -> anyhow::Result<()> {
        let payload = notification.render_payload(&target.format);
        let body = serde_json::to_vec(&payload)?;

        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            HeaderName::from_static(HEADER_WEBHOOK_TIMESTAMP),
            HeaderValue::from_str(&now_ms.to_string())?,
        );
        if let Ok(fp_val) = HeaderValue::from_str(&notification.fingerprint) {
            headers.insert(HeaderName::from_static(HEADER_WEBHOOK_EVENT_ID), fp_val);
        }
        if let Some(ref secret) = target.hmac_secret {
            let sig = compute_webhook_hmac_signature(secret, now_ms, &body);
            headers.insert(
                HeaderName::from_static(HEADER_WEBHOOK_SIGNATURE),
                HeaderValue::from_str(&sig)?,
            );
        }
        for (k, v) in &target.custom_headers {
            headers.insert(HeaderName::from_bytes(k.as_bytes())?, HeaderValue::from_str(v)?);
        }

        let mut attempt = 0u32;
        loop {
            let req = self
                .client
                .post(&target.url)
                .timeout(Duration::from_millis(target.timeout_ms.max(100)))
                .headers(headers.clone())
                .body(body.clone());

            match req.send().await {
                Ok(resp) if resp.status().is_success() => return Ok(()),
                Ok(resp) => {
                    let code = resp.status().as_u16();
                    let retryable = code == 429 || code >= 500;
                    if !retryable || attempt >= target.max_retries {
                        anyhow::bail!("webhook POST failed with HTTP {code}");
                    }
                }
                Err(err) => {
                    if attempt >= target.max_retries {
                        return Err(err.into());
                    }
                }
            }
            let delay = target
                .initial_backoff_ms
                .saturating_mul(1u64 << attempt.min(6));
            attempt += 1;
            self.stats.retry_attempts.fetch_add(1, Ordering::Relaxed);
            tokio::time::sleep(Duration::from_millis(delay)).await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, body::Bytes, extract::State, http::HeaderMap as AxumHeaders, routing::post};

    #[tokio::test]
    async fn webhook_dispatcher_signs_hmac_sha256_and_enforces_cooldown_dedup() {
        let captured = Arc::new(Mutex::new(Vec::<(String, Bytes)>::new()));
        let state = Arc::clone(&captured);
        let app = Router::new()
            .route(
                "/hook",
                post(
                    |State(st): State<Arc<Mutex<Vec<(String, Bytes)>>>>,
                     headers: AxumHeaders,
                     body: Bytes| async move {
                        let sig = headers
                            .get(HEADER_WEBHOOK_SIGNATURE)
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or_default()
                            .to_owned();
                        st.lock().unwrap().push((sig, body));
                        axum::http::StatusCode::OK
                    },
                ),
            )
            .with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let dispatcher = AlertWebhookDispatcher::new();
        dispatcher.add_target(WebhookTargetConfig::generic_signed(
            "ops-hook",
            format!("http://{addr}/hook"),
            Some("top-secret-key".to_owned()),
        ));

        let alert = SloBurnAlertEvent {
            slo_id: "chat-avail".to_owned(),
            display_name: "Chat 99.5%".to_owned(),
            state: SloAlertState::Firing(SloAlertSeverity::CriticalPage),
            timestamp_unix_nano: 1_000_000,
            observed_sli: 0.92,
            target_objective: 0.995,
            long_window_burn_rate: 16.0,
            short_window_burn_rate: 18.0,
            error_budget_remaining_ratio: 0.40,
            summary: "critical burn".to_owned(),
        };
        let notif = UnifiedAlertNotification::from_slo_event(&alert);

        let (ok1, sup1, fail1) = dispatcher.dispatch_at(&notif, 10_000).await;
        assert_eq!((ok1, sup1, fail1), (1, 0, 0));

        // Duplicate within 300s cooldown is suppressed!
        let (ok2, sup2, fail2) = dispatcher.dispatch_at(&notif, 20_000).await;
        assert_eq!((ok2, sup2, fail2), (0, 1, 0));

        let items = captured.lock().unwrap();
        assert_eq!(items.len(), 1);
        assert!(verify_webhook_hmac_signature(
            "top-secret-key",
            10_000,
            &items[0].1,
            &items[0].0
        ));
    }
}
