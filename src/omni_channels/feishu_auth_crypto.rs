use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::time::Duration;

use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;

use super::card_ast::constant_time_eq;
use super::error::{OmniError, OmniResult, PlatformId};
use super::webhook_http::{RawWebhookRequest, decode_hex_bytes};

/// Feishu (Mainland China) vs Lark (Global) OpenAPI region endpoints.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FeishuRegion {
    FeishuCn,
    LarkGlobal,
}

impl FeishuRegion {
    pub fn default_base_url(self) -> &'static str {
        match self {
            Self::FeishuCn => "https://open.feishu.cn/open-apis",
            Self::LarkGlobal => "https://open.larksuite.com/open-apis",
        }
    }
}

#[derive(Debug, Clone)]
struct CachedTenantToken {
    access_token: String,
    expires_at_ms: i64,
}

/// Manages Feishu/Lark `tenant_access_token` lifecycle with proactive pre-expiry refresh
/// and single-flight async mutex serialization to prevent token-refresh stampedes.
pub struct FeishuTokenManager {
    app_id: String,
    app_secret: String,
    api_base_url: String,
    refresh_margin_ms: i64,
    cache: AsyncMutex<Option<CachedTenantToken>>,
}

impl FeishuTokenManager {
    pub fn new(
        app_id: impl Into<String>,
        app_secret: impl Into<String>,
        api_base_url: impl Into<String>,
    ) -> Self {
        Self {
            app_id: app_id.into(),
            app_secret: app_secret.into(),
            api_base_url: api_base_url.into(),
            refresh_margin_ms: 5 * 60 * 1_000,
            cache: AsyncMutex::new(None),
        }
    }

    /// Inject a pre-fetched or test token with explicit expiration epoch (ms).
    pub async fn seed_token(&self, token: impl Into<String>, expires_at_ms: i64) {
        let mut guard = self.cache.lock().await;
        *guard = Some(CachedTenantToken {
            access_token: token.into(),
            expires_at_ms,
        });
    }

    /// Invalidate cached token upon receiving Feishu auth-expired codes (`99991663` / `99991661`).
    pub async fn invalidate(&self) {
        let mut guard = self.cache.lock().await;
        *guard = None;
    }

    /// Obtain a valid `tenant_access_token`, refreshing from `/auth/v3/tenant_access_token/internal` if needed.
    pub async fn get_valid_token(&self, http: &Client, now_ms: i64) -> OmniResult<String> {
        let mut guard = self.cache.lock().await;
        if let Some(cached) = guard.as_ref()
            && now_ms.saturating_add(self.refresh_margin_ms) < cached.expires_at_ms
        {
            return Ok(cached.access_token.clone());
        }

        let url = format!(
            "{}/auth/v3/tenant_access_token/internal",
            self.api_base_url.trim_end_matches('/')
        );
        let resp = http
            .post(&url)
            .timeout(Duration::from_secs(12))
            .json(&json!({
                "app_id": self.app_id,
                "app_secret": self.app_secret,
            }))
            .send()
            .await
            .map_err(|e| OmniError::Transport {
                platform: PlatformId::Feishu,
                reason: format!("tenant_access_token request failed: {e}"),
            })?;

        let status = resp.status().as_u16();
        let body_text = resp.text().await.map_err(|e| OmniError::Transport {
            platform: PlatformId::Feishu,
            reason: e.to_string(),
        })?;
        let parsed: Value = serde_json::from_str(&body_text).map_err(|e| {
            OmniError::MalformedWirePayload {
                platform: PlatformId::Feishu,
                reason: format!("invalid auth JSON: {e}"),
            }
        })?;

        let code = parsed.get("code").and_then(Value::as_i64).unwrap_or(-1);
        if !(200..=299).contains(&status) || code != 0 {
            let msg = parsed
                .get("msg")
                .and_then(Value::as_str)
                .unwrap_or("tenant_access_token failure");
            return Err(OmniError::AuthFailure {
                platform: PlatformId::Feishu,
                reason: format!("HTTP {status} code={code}: {msg}"),
                token_expired: false,
            });
        }

        let token = parsed
            .get("tenant_access_token")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| OmniError::AuthFailure {
                platform: PlatformId::Feishu,
                reason: "missing tenant_access_token in auth response".into(),
                token_expired: false,
            })?
            .to_string();
        let expire_secs = parsed.get("expire").and_then(Value::as_i64).unwrap_or(7_200);
        let expires_at_ms = now_ms.saturating_add(expire_secs.max(60) * 1_000);

        *guard = Some(CachedTenantToken {
            access_token: token.clone(),
            expires_at_ms,
        });
        Ok(token)
    }
}

/// Cryptographic verifier and event-ID deduplicator for Feishu Event Subscription v2.0
/// and Interactive Card Action Callbacks.
///
/// Feishu v2 signature formula:
/// `X-Lark-Signature == hex(SHA256(X-Lark-Request-Timestamp + X-Lark-Request-Nonce + encrypt_key + raw_body))`
pub struct FeishuWebhookSecurity {
    encrypt_key: Option<String>,
    verification_token: Option<String>,
    max_skew_seconds: i64,
    dedup_window: Mutex<FeishuEventDedupRing>,
}

struct FeishuEventDedupRing {
    capacity: usize,
    ttl_ms: i64,
    seen: HashMap<String, i64>,
    order: VecDeque<(String, i64)>,
}

impl FeishuEventDedupRing {
    fn new(capacity: usize, ttl_ms: i64) -> Self {
        Self {
            capacity: capacity.max(256),
            ttl_ms: ttl_ms.max(60_000),
            seen: HashMap::new(),
            order: VecDeque::new(),
        }
    }

    fn check_fresh(&mut self, event_id: &str, now_ms: i64) -> bool {
        while let Some((front_id, ts)) = self.order.front() {
            if now_ms.saturating_sub(*ts) > self.ttl_ms {
                let id = front_id.clone();
                self.order.pop_front();
                self.seen.remove(&id);
            } else {
                break;
            }
        }
        if let Some(&prev) = self.seen.get(event_id)
            && now_ms.saturating_sub(prev) <= self.ttl_ms
        {
            return false;
        }
        while self.seen.len() >= self.capacity {
            let Some((old, _)) = self.order.pop_front() else { break };
            self.seen.remove(&old);
        }
        self.seen.insert(event_id.to_string(), now_ms);
        self.order.push_back((event_id.to_string(), now_ms));
        true
    }
}

impl FeishuWebhookSecurity {
    pub fn new(
        encrypt_key: Option<String>,
        verification_token: Option<String>,
        max_skew_seconds: i64,
    ) -> Self {
        Self {
            encrypt_key: encrypt_key.filter(|s| !s.is_empty()),
            verification_token: verification_token.filter(|s| !s.is_empty()),
            max_skew_seconds: max_skew_seconds.max(60),
            dedup_window: Mutex::new(FeishuEventDedupRing::new(4_096, 6 * 3_600 * 1_000)),
        }
    }

    /// Compute Feishu `X-Lark-Signature` hex digest for testing or outbound simulation.
    pub fn compute_lark_signature(
        timestamp: &str,
        nonce: &str,
        encrypt_key: &str,
        raw_body: &[u8],
    ) -> String {
        let mut hasher = Sha256::new();
        hasher.update(timestamp.as_bytes());
        hasher.update(nonce.as_bytes());
        hasher.update(encrypt_key.as_bytes());
        hasher.update(raw_body);
        let digest = hasher.finalize();
        let mut out = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut out, "{b:02x}");
        }
        out
    }

    /// Verify Feishu `X-Lark-Signature` headers (when signed) and/or payload `token` field.
    pub fn verify_webhook(
        &self,
        req: &RawWebhookRequest,
        parsed_body: &Value,
        now_ms: i64,
    ) -> OmniResult<()> {
        let outer_type = parsed_body.get("type").and_then(Value::as_str).unwrap_or("");

        // Verify SHA-256 header signature whenever `encrypt_key` is configured and non-handshake,
        // or whenever `X-Lark-Signature` is present on the request.
        let sig_hdr = req.header("x-lark-signature");
        if let Some(enc_key) = &self.encrypt_key
            && (sig_hdr.is_some() || outer_type != "url_verification")
        {
            let ts_str = req.header("x-lark-request-timestamp").ok_or_else(|| {
                OmniError::SignatureMismatch {
                    platform: PlatformId::Feishu,
                    detail: "missing X-Lark-Request-Timestamp header".into(),
                }
            })?;
            let nonce_str =
                req.header("x-lark-request-nonce")
                    .ok_or_else(|| OmniError::SignatureMismatch {
                        platform: PlatformId::Feishu,
                        detail: "missing X-Lark-Request-Nonce header".into(),
                    })?;
            let provided_hex = sig_hdr.ok_or_else(|| OmniError::SignatureMismatch {
                platform: PlatformId::Feishu,
                detail: "missing X-Lark-Signature header".into(),
            })?;

            let ts_sec = parse_feishu_header_epoch_sec(ts_str).ok_or_else(|| {
                OmniError::SignatureMismatch {
                    platform: PlatformId::Feishu,
                    detail: "invalid X-Lark-Request-Timestamp integer".into(),
                }
            })?;
            let skew = ((now_ms / 1_000) - ts_sec).abs();
            if skew > self.max_skew_seconds {
                return Err(OmniError::ReplayRejected {
                    platform: PlatformId::Feishu,
                    skew_seconds: skew,
                    event_id: None,
                });
            }

            let provided_bytes =
                decode_hex_bytes(provided_hex).ok_or_else(|| OmniError::SignatureMismatch {
                    platform: PlatformId::Feishu,
                    detail: "X-Lark-Signature is not valid hex".into(),
                })?;

            let mut hasher = Sha256::new();
            hasher.update(ts_str.as_bytes());
            hasher.update(nonce_str.as_bytes());
            hasher.update(enc_key.as_bytes());
            hasher.update(&req.body);
            let expected = hasher.finalize();

            if !constant_time_eq(&provided_bytes, &expected) {
                return Err(OmniError::SignatureMismatch {
                    platform: PlatformId::Feishu,
                    detail: "X-Lark-Signature SHA-256 digest mismatch".into(),
                });
            }
        }

        // Verify `verification_token` inside v2 `header.token` or v1 top-level `token` if configured.
        if let Some(expected_tok) = &self.verification_token {
            let body_tok = parsed_body
                .get("header")
                .and_then(|h| h.get("token"))
                .or_else(|| parsed_body.get("token"))
                .and_then(Value::as_str)
                .unwrap_or("");
            if !body_tok.is_empty()
                && !constant_time_eq(body_tok.as_bytes(), expected_tok.as_bytes())
            {
                return Err(OmniError::SignatureMismatch {
                    platform: PlatformId::Feishu,
                    detail: "Feishu verification_token mismatch".into(),
                });
            }
        }

        Ok(())
    }

    /// Check and record Feishu `header.event_id` (or v1 `uuid`) to suppress 3s-timeout duplicate retries.
    pub fn check_and_record_event_id(&self, event_id: &str, now_ms: i64) -> bool {
        if event_id.trim().is_empty() {
            return true;
        }
        let mut guard = self.dedup_window.lock().unwrap_or_else(|e| e.into_inner());
        guard.check_fresh(event_id.trim(), now_ms)
    }
}

fn parse_feishu_header_epoch_sec(raw: &str) -> Option<i64> {
    let val = raw.trim().parse::<i64>().ok()?;
    // Feishu events send seconds (10 digits), while some card gateways send milliseconds (13 digits).
    if val > 100_000_000_000 {
        Some(val / 1_000)
    } else {
        Some(val)
    }
}
