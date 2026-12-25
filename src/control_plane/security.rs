//! Control Plane security stack: HMAC-SHA256 session & bearer tokens, CSRF
//! double-submit + HMAC nonce protection, DNS-rebinding / loopback / Origin
//! guard, token-bucket rate limiter, and security headers middleware.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::sync::Mutex;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use rand::Rng;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::control_plane::error::{ControlPlaneError, CpResult, now_epoch_ms};
use crate::control_plane::extract::{
    AccessRole, AuthMethodKind, AuthPolicy, AuthPrincipal, RequestContext,
};
use crate::control_plane::http::{HttpResponse, IntoResponse, SameSite, SetCookie};
use crate::control_plane::router::{BoxFuture, Middleware, Next};

type HmacSha256 = Hmac<Sha256>;

pub const SESSION_COOKIE_NAME: &str = "aumn_cp_session";
pub const CSRF_COOKIE_NAME: &str = "aumn_cp_csrf";
pub const CSRF_HEADER_NAME: &str = "x-csrf-token";

/// Constant-time byte comparison to prevent timing side-channels on HMAC tags & API keys.
pub fn constant_time_eq(lhs: &[u8], rhs: &[u8]) -> bool {
    if lhs.len() != rhs.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&a, &b) in lhs.iter().zip(rhs.iter()) {
        diff |= a ^ b;
    }
    diff == 0
}

/// Static bearer API key entry configured for CLI/TUI or automation clients.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StaticApiKey {
    pub key_id: String,
    pub subject: String,
    pub secret_sha256_hex: String,
    pub role: AccessRole,
    pub scopes: Vec<String>,
}

impl StaticApiKey {
    pub fn from_plaintext(
        key_id: impl Into<String>,
        subject: impl Into<String>,
        plaintext_secret: &str,
        role: AccessRole,
        scopes: Vec<String>,
    ) -> Self {
        Self {
            key_id: key_id.into(),
            subject: subject.into(),
            secret_sha256_hex: sha256_hex(plaintext_secret.as_bytes()),
            role,
            scopes,
        }
    }

    pub fn matches_secret(&self, candidate: &str) -> bool {
        let candidate_hex = sha256_hex(candidate.as_bytes());
        constant_time_eq(
            self.secret_sha256_hex.as_bytes(),
            candidate_hex.as_bytes(),
        )
    }
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Claims serialized and signed inside HMAC-SHA256 session and bearer tokens.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedTokenClaims {
    pub jti: String,
    pub sub: String,
    pub role: AccessRole,
    #[serde(default)]
    pub scopes: Vec<String>,
    pub csrf: String,
    pub iat_ms: i64,
    pub exp_ms: i64,
}

/// Configuration for Control Plane authentication, origin guards, and rate limiting.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SecurityConfig {
    pub hmac_secret: Vec<u8>,
    pub session_ttl_secs: u64,
    pub require_loopback_peer: bool,
    pub allow_implicit_loopback_viewer: bool,
    pub enforce_csrf: bool,
    pub enforce_host_guard: bool,
    pub enforce_origin_guard: bool,
    pub allowed_hosts: Vec<String>,
    pub allowed_origins: Vec<String>,
    pub read_rate_limit_per_min: u32,
    pub read_burst: u32,
    pub write_rate_limit_per_min: u32,
    pub write_burst: u32,
    pub static_api_keys: Vec<StaticApiKey>,
}

impl Default for SecurityConfig {
    fn default() -> Self {
        let mut random_secret = vec![0u8; 32];
        rand::rng().fill(&mut random_secret[..]);
        Self {
            hmac_secret: random_secret,
            session_ttl_secs: 12 * 3600,
            require_loopback_peer: true,
            allow_implicit_loopback_viewer: false,
            enforce_csrf: true,
            enforce_host_guard: true,
            enforce_origin_guard: true,
            allowed_hosts: vec![
                "127.0.0.1".to_string(),
                "localhost".to_string(),
                "[::1]".to_string(),
            ],
            allowed_origins: vec![
                "http://127.0.0.1".to_string(),
                "http://localhost".to_string(),
                "http://[::1]".to_string(),
            ],
            read_rate_limit_per_min: 600,
            read_burst: 120,
            write_rate_limit_per_min: 180,
            write_burst: 45,
            static_api_keys: Vec::new(),
        }
    }
}

impl SecurityConfig {
    pub fn with_deterministic_secret(mut self, secret: impl AsRef<[u8]>) -> Self {
        self.hmac_secret = secret.as_ref().to_vec();
        self
    }

    pub fn with_api_key(mut self, api_key: StaticApiKey) -> Self {
        self.static_api_keys.push(api_key);
        self
    }
}

/// Issued session bundle containing the signed token, bound CSRF token, and cookies.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IssuedSession {
    pub token: String,
    pub csrf_token: String,
    pub claims: SignedTokenClaims,
}

impl IssuedSession {
    pub fn session_cookie(&self, ttl_secs: u64) -> SetCookie {
        SetCookie::new(SESSION_COOKIE_NAME, &self.token)
            .with_http_only(true)
            .with_same_site(SameSite::Strict)
            .with_path("/")
            .with_max_age(ttl_secs as i64)
    }

    pub fn csrf_cookie(&self, ttl_secs: u64) -> SetCookie {
        SetCookie::new(CSRF_COOKIE_NAME, &self.csrf_token)
            .with_http_only(false)
            .with_same_site(SameSite::Strict)
            .with_path("/")
            .with_max_age(ttl_secs as i64)
    }
}

/// Continuous-refill token bucket tracking per-client / per-principal request rates.
#[derive(Debug, Clone)]
struct TokenBucket {
    tokens: f64,
    last_refill_ms: i64,
}

/// Evaluation snapshot returned by the rate limiter for header injection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateLimitDecision {
    pub allowed: bool,
    pub limit: u32,
    pub remaining: u32,
    pub retry_after_secs: u64,
    pub reset_after_secs: u64,
}

/// Dual-tier (read vs write) token-bucket rate limiter with automatic stale bucket pruning.
pub struct RateLimiter {
    read_rate_per_min: u32,
    read_burst: u32,
    write_rate_per_min: u32,
    write_burst: u32,
    buckets: Mutex<HashMap<String, TokenBucket>>,
}

impl RateLimiter {
    pub fn new(
        read_rate_per_min: u32,
        read_burst: u32,
        write_rate_per_min: u32,
        write_burst: u32,
    ) -> Self {
        Self {
            read_rate_per_min: read_rate_per_min.max(1),
            read_burst: read_burst.max(1),
            write_rate_per_min: write_rate_per_min.max(1),
            write_burst: write_burst.max(1),
            buckets: Mutex::new(HashMap::new()),
        }
    }

    pub fn check(&self, key: &str, is_mutation: bool) -> RateLimitDecision {
        let (rate_per_min, burst) = if is_mutation {
            (self.write_rate_per_min, self.write_burst)
        } else {
            (self.read_rate_per_min, self.read_burst)
        };
        let tier_key = format!("{}:{key}", if is_mutation { "w" } else { "r" });
        let now_ms = now_epoch_ms();
        let refill_per_ms = f64::from(rate_per_min) / 60_000.0;
        let max_tokens = f64::from(burst);

        let mut map = self.buckets.lock().unwrap_or_else(|e| e.into_inner());
        if map.len() > 4096 {
            let cutoff = now_ms - 10 * 60_000;
            map.retain(|_, b| b.last_refill_ms >= cutoff);
        }

        let bucket = map.entry(tier_key).or_insert(TokenBucket {
            tokens: max_tokens,
            last_refill_ms: now_ms,
        });

        let elapsed_ms = (now_ms - bucket.last_refill_ms).max(0) as f64;
        bucket.tokens = (bucket.tokens + elapsed_ms * refill_per_ms).min(max_tokens);
        bucket.last_refill_ms = now_ms;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            let deficit = (max_tokens - bucket.tokens).max(0.0);
            let reset_secs = ((deficit / (refill_per_ms * 1000.0)).ceil() as u64).max(1);
            RateLimitDecision {
                allowed: true,
                limit: rate_per_min,
                remaining: bucket.tokens.floor() as u32,
                retry_after_secs: 0,
                reset_after_secs: reset_secs,
            }
        } else {
            let needed = 1.0 - bucket.tokens;
            let wait_secs = ((needed / (refill_per_ms * 1000.0)).ceil() as u64).max(1);
            RateLimitDecision {
                allowed: false,
                limit: rate_per_min,
                remaining: 0,
                retry_after_secs: wait_secs,
                reset_after_secs: wait_secs,
            }
        }
    }
}

/// Central security service coordinating HMAC signing, CSRF binding, revocation,
/// DNS-rebinding / Origin validation, and rate limiting.
pub struct SecurityManager {
    config: SecurityConfig,
    revoked_jtis: Mutex<BTreeMap<String, i64>>,
    rate_limiter: RateLimiter,
}

impl SecurityManager {
    pub fn new(config: SecurityConfig) -> Self {
        let limiter = RateLimiter::new(
            config.read_rate_limit_per_min,
            config.read_burst,
            config.write_rate_limit_per_min,
            config.write_burst,
        );
        Self {
            config,
            revoked_jtis: Mutex::new(BTreeMap::new()),
            rate_limiter: limiter,
        }
    }

    pub fn config(&self) -> &SecurityConfig {
        &self.config
    }

    /// Issues a new HMAC-SHA256 signed session/bearer token and bound CSRF token.
    pub fn issue_session(
        &self,
        subject: impl Into<String>,
        role: AccessRole,
        scopes: Vec<String>,
        ttl_override_secs: Option<u64>,
    ) -> IssuedSession {
        let now_ms = now_epoch_ms();
        let ttl_secs = ttl_override_secs.unwrap_or(self.config.session_ttl_secs).max(60);
        let jti = format!("jti_{}", Uuid::new_v4().simple());
        let csrf_nonce = format!("csrf_{}", Uuid::new_v4().simple());
        let claims = SignedTokenClaims {
            jti: jti.clone(),
            sub: subject.into(),
            role,
            scopes,
            csrf: csrf_nonce.clone(),
            iat_ms: now_ms,
            exp_ms: now_ms + (ttl_secs as i64) * 1000,
        };
        let token = self.sign_claims(&claims);
        let csrf_token = self.compute_csrf_token(&jti, &csrf_nonce);
        IssuedSession {
            token,
            csrf_token,
            claims,
        }
    }

    fn sign_claims(&self, claims: &SignedTokenClaims) -> String {
        let payload = serde_json::to_vec(claims).expect("SignedTokenClaims serializable");
        let payload_b64 = URL_SAFE_NO_PAD.encode(&payload);
        let sig = self.hmac_tag(b"aumn.cp.token.v1.", payload_b64.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(sig);
        format!("acp1.{payload_b64}.{sig_b64}")
    }

    fn compute_csrf_token(&self, jti: &str, csrf_nonce: &str) -> String {
        let msg = format!("{jti}:{csrf_nonce}");
        let tag = self.hmac_tag(b"aumn.cp.csrf.v1.", msg.as_bytes());
        format!("{csrf_nonce}.{}", URL_SAFE_NO_PAD.encode(&tag[..16]))
    }

    fn hmac_tag(&self, domain_sep: &[u8], message: &[u8]) -> Vec<u8> {
        let mut mac =
            HmacSha256::new_from_slice(&self.config.hmac_secret).expect("HMAC accepts any key");
        mac.update(domain_sep);
        mac.update(message);
        mac.finalize().into_bytes().to_vec()
    }

    /// Verifies an `acp1.<payload>.<sig>` HMAC token and checks expiration + revocation list.
    pub fn verify_hmac_token(&self, raw_token: &str) -> CpResult<SignedTokenClaims> {
        let mut parts = raw_token.trim().split('.');
        let prefix = parts.next().unwrap_or("");
        let payload_b64 = parts.next().unwrap_or("");
        let sig_b64 = parts.next().unwrap_or("");
        if prefix != "acp1" || payload_b64.is_empty() || sig_b64.is_empty() || parts.next().is_some()
        {
            return Err(ControlPlaneError::invalid_token(
                "malformed control plane token envelope",
            ));
        }

        let provided_sig = URL_SAFE_NO_PAD
            .decode(sig_b64)
            .map_err(|_| ControlPlaneError::invalid_token("invalid base64url token signature"))?;
        let expected_sig = self.hmac_tag(b"aumn.cp.token.v1.", payload_b64.as_bytes());
        if !constant_time_eq(&provided_sig, &expected_sig) {
            return Err(ControlPlaneError::invalid_token(
                "HMAC token signature verification failed",
            ));
        }

        let payload_bytes = URL_SAFE_NO_PAD
            .decode(payload_b64)
            .map_err(|_| ControlPlaneError::invalid_token("invalid base64url token payload"))?;
        let claims: SignedTokenClaims = serde_json::from_slice(&payload_bytes)
            .map_err(|_| ControlPlaneError::invalid_token("malformed token claims JSON"))?;

        let now_ms = now_epoch_ms();
        if claims.exp_ms <= now_ms {
            return Err(ControlPlaneError::expired_token("session or bearer token expired"));
        }
        if self.is_revoked(&claims.jti, now_ms) {
            return Err(ControlPlaneError::revoked_token());
        }
        Ok(claims)
    }

    /// Revokes a token ID until its natural expiration timestamp.
    pub fn revoke_token(&self, jti: impl Into<String>, exp_ms: i64) {
        let now_ms = now_epoch_ms();
        let mut guard = self.revoked_jtis.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, &mut expiry| expiry > now_ms);
        guard.insert(jti.into(), exp_ms);
    }

    fn is_revoked(&self, jti: &str, now_ms: i64) -> bool {
        let guard = self.revoked_jtis.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(jti).is_some_and(|&exp| exp > now_ms)
    }

    /// Authenticates a request via `Authorization: Bearer ...`, session cookie, or implicit loopback policy.
    pub fn authenticate<S>(&self, ctx: &RequestContext<S>) -> CpResult<Option<AuthPrincipal>> {
        if let Some(bearer) = ctx.request.headers.bearer_token() {
            if bearer.starts_with("acp1.") {
                let claims = self.verify_hmac_token(bearer)?;
                return Ok(Some(AuthPrincipal {
                    subject: claims.sub,
                    role: claims.role,
                    scopes: claims.scopes,
                    token_id: claims.jti,
                    csrf_nonce: Some(claims.csrf),
                    method: AuthMethodKind::HmacBearerToken,
                    issued_at_ms: claims.iat_ms,
                    expires_at_ms: Some(claims.exp_ms),
                }));
            }
            for key in &self.config.static_api_keys {
                if key.matches_secret(bearer) {
                    return Ok(Some(AuthPrincipal {
                        subject: key.subject.clone(),
                        role: key.role,
                        scopes: key.scopes.clone(),
                        token_id: key.key_id.clone(),
                        csrf_nonce: None,
                        method: AuthMethodKind::BearerApiKey,
                        issued_at_ms: ctx.request.received_at_ms,
                        expires_at_ms: None,
                    }));
                }
            }
            return Err(ControlPlaneError::invalid_token(
                "unrecognized bearer token or API key",
            ));
        }

        if let Some(cookie_tok) = ctx.request.cookies.get(SESSION_COOKIE_NAME)
            && !cookie_tok.is_empty()
        {
            let claims = self.verify_hmac_token(cookie_tok)?;
            return Ok(Some(AuthPrincipal {
                subject: claims.sub,
                role: claims.role,
                scopes: claims.scopes,
                token_id: claims.jti,
                csrf_nonce: Some(claims.csrf),
                method: AuthMethodKind::HmacSessionCookie,
                issued_at_ms: claims.iat_ms,
                expires_at_ms: Some(claims.exp_ms),
            }));
        }

        if self.config.allow_implicit_loopback_viewer && is_peer_loopback(ctx) {
            return Ok(Some(AuthPrincipal {
                subject: "local-loopback".to_string(),
                role: AccessRole::Viewer,
                scopes: vec!["read".to_string()],
                token_id: "loopback_implicit".to_string(),
                csrf_nonce: None,
                method: AuthMethodKind::LoopbackImplicit,
                issued_at_ms: ctx.request.received_at_ms,
                expires_at_ms: None,
            }));
        }

        Ok(None)
    }

    /// Validates peer loopback address, `Host` header (DNS-rebinding defense), and `Origin`/`Referer`.
    pub fn verify_network_and_origin<S>(&self, ctx: &RequestContext<S>) -> CpResult<()> {
        if self.config.require_loopback_peer
            && let Some(peer) = ctx.request.peer_addr
            && !is_ip_loopback(peer.ip())
        {
            return Err(ControlPlaneError::loopback_required(&peer.to_string()));
        }

        if self.config.enforce_host_guard
            && let Some(raw_host) = ctx.request.headers.get("host")
        {
            let host_only = strip_port_from_host(raw_host);
            let allowed = self
                .config
                .allowed_hosts
                .iter()
                .any(|h| h.eq_ignore_ascii_case(host_only));
            if !allowed {
                return Err(ControlPlaneError::host_forbidden(raw_host));
            }
        }

        if self.config.enforce_origin_guard && ctx.request.method.requires_csrf_protection() {
            if let Some(origin) = ctx.request.headers.get("origin") {
                if !self.is_allowed_origin(origin) {
                    return Err(ControlPlaneError::origin_forbidden(origin));
                }
            } else if let Some(referer) = ctx.request.headers.get("referer")
                && !self.is_allowed_origin(referer)
            {
                return Err(ControlPlaneError::origin_forbidden(referer));
            }
        }
        Ok(())
    }

    fn is_allowed_origin(&self, origin_or_referer: &str) -> bool {
        let trimmed = origin_or_referer.trim();
        if trimmed.eq_ignore_ascii_case("null") {
            return false;
        }
        self.config.allowed_origins.iter().any(|allowed_prefix| {
            let lower_cand = trimmed.to_ascii_lowercase();
            let lower_allow = allowed_prefix.to_ascii_lowercase();
            if !lower_cand.starts_with(&lower_allow) {
                return false;
            }
            let rest = &lower_cand[lower_allow.len()..];
            rest.is_empty() || rest.starts_with(':') || rest.starts_with('/')
        })
    }

    /// Validates `X-CSRF-Token` on state-mutating requests authenticated via browser cookies.
    pub fn verify_csrf<S>(
        &self,
        ctx: &RequestContext<S>,
        principal: &AuthPrincipal,
    ) -> CpResult<()> {
        if !self.config.enforce_csrf
            || !ctx.request.method.requires_csrf_protection()
            || principal.method != AuthMethodKind::HmacSessionCookie
        {
            return Ok(());
        }
        let Some(nonce) = principal.csrf_nonce.as_deref() else {
            return Err(ControlPlaneError::csrf_mismatch(
                "cookie session missing bound CSRF nonce",
            ));
        };
        let header_csrf = ctx
            .request
            .headers
            .get(CSRF_HEADER_NAME)
            .ok_or_else(|| ControlPlaneError::csrf_mismatch("missing X-CSRF-Token header"))?;
        let expected = self.compute_csrf_token(&principal.token_id, nonce);
        if !constant_time_eq(header_csrf.trim().as_bytes(), expected.as_bytes()) {
            return Err(ControlPlaneError::csrf_mismatch(
                "X-CSRF-Token does not match active session",
            ));
        }
        if let Some(cookie_csrf) = ctx.request.cookies.get(CSRF_COOKIE_NAME)
            && !constant_time_eq(cookie_csrf.as_bytes(), expected.as_bytes())
        {
            return Err(ControlPlaneError::csrf_mismatch(
                "CSRF cookie double-submit mismatch",
            ));
        }
        Ok(())
    }

    pub fn check_rate_limit(&self, key: &str, is_mutation: bool) -> RateLimitDecision {
        self.rate_limiter.check(key, is_mutation)
    }
}

fn is_ip_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn is_peer_loopback<S>(ctx: &RequestContext<S>) -> bool {
    ctx.request
        .peer_addr
        .map(|a| is_ip_loopback(a.ip()))
        .unwrap_or(true)
}

fn strip_port_from_host(raw_host: &str) -> &str {
    let trimmed = raw_host.trim();
    if let Some(bracket_end) = trimmed.find(']') {
        return &trimmed[..=bracket_end];
    }
    trimmed.split(':').next().unwrap_or(trimmed)
}

/// Trait implemented by application state types exposing a `SecurityManager`.
pub trait HasSecurityManager {
    fn security_manager(&self) -> &SecurityManager;
}

/// End-to-end security middleware enforcing loopback/Host/Origin guards, rate limits,
/// authentication, RBAC role checks, CSRF verification, and hardened response headers.
#[derive(Default)]
pub struct SecurityMiddleware;

impl<S> Middleware<S> for SecurityMiddleware
where
    S: HasSecurityManager + Send + Sync + 'static,
{
    fn name(&self) -> &'static str {
        "security_guard"
    }

    fn handle<'a>(
        &'a self,
        mut ctx: RequestContext<S>,
        next: Next<'a, S>,
    ) -> BoxFuture<'a, HttpResponse> {
        Box::pin(async move {
            let req_id = ctx.request.request_id.clone();
            let req_path = ctx.request.path.clone();
            let is_mutation = ctx.request.method.requires_csrf_protection();

            let check_result: CpResult<RateLimitDecision> = (|| {
                let sec = ctx.state.security_manager();
                sec.verify_network_and_origin(&ctx)?;
                let principal = sec.authenticate(&ctx)?;

                let rate_key = principal
                    .as_ref()
                    .map(|p| format!("sub:{}", p.subject))
                    .unwrap_or_else(|| format!("ip:{}", ctx.client_ip_key()));
                let decision = sec.check_rate_limit(&rate_key, is_mutation);
                if !decision.allowed {
                    return Err(ControlPlaneError::rate_limited(
                        decision.retry_after_secs,
                        decision.limit,
                    ));
                }

                match ctx.route_policy {
                    AuthPolicy::Public => {}
                    AuthPolicy::RequireRole(min_role) => {
                        let Some(ref p) = principal else {
                            return Err(ControlPlaneError::unauthorized(
                                "valid bearer token or Studio session required",
                            ));
                        };
                        if !p.role.satisfies(min_role) {
                            return Err(ControlPlaneError::insufficient_scope(min_role.as_str()));
                        }
                        sec.verify_csrf(&ctx, p)?;
                    }
                }
                ctx.principal = principal;
                Ok(decision)
            })();

            let (mut response, rate_info) = match check_result {
                Ok(decision) => (next.run(ctx).await, Some(decision)),
                Err(err) => {
                    let enriched = err.with_request_id(&req_id).with_instance(&req_path);
                    (enriched.into_response(), None)
                }
            };

            apply_hardened_security_headers(&mut response, rate_info);
            response
        })
    }
}

/// Attaches hardened browser security headers and RFC rate-limit headers to every response.
pub fn apply_hardened_security_headers(
    response: &mut HttpResponse,
    rate: Option<RateLimitDecision>,
) {
    if !response.headers.contains("x-content-type-options") {
        response
            .headers
            .insert("X-Content-Type-Options", "nosniff");
    }
    if !response.headers.contains("x-frame-options") {
        response.headers.insert("X-Frame-Options", "DENY");
    }
    if !response.headers.contains("referrer-policy") {
        response.headers.insert("Referrer-Policy", "no-referrer");
    }
    if !response.headers.contains("cross-origin-resource-policy") {
        response
            .headers
            .insert("Cross-Origin-Resource-Policy", "same-origin");
    }
    if !response.headers.contains("content-security-policy") {
        response.headers.insert(
            "Content-Security-Policy",
            "default-src 'self'; script-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; connect-src 'self'; frame-ancestors 'none'; base-uri 'self'",
        );
    }
    if let Some(d) = rate {
        response
            .headers
            .insert("X-RateLimit-Limit", d.limit.to_string());
        response
            .headers
            .insert("X-RateLimit-Remaining", d.remaining.to_string());
        response
            .headers
            .insert("X-RateLimit-Reset", d.reset_after_secs.to_string());
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use super::*;
    use crate::control_plane::http::{HttpMethod, HttpRequest};

    #[test]
    fn hmac_session_csrf_and_revocation_lifecycle() {
        let cfg = SecurityConfig::default().with_deterministic_secret(b"test-hmac-key-32-bytes!!");
        let mgr = SecurityManager::new(cfg);

        let session = mgr.issue_session("alice", AccessRole::Operator, vec!["chat".into()], None);
        let verified = mgr.verify_hmac_token(&session.token).unwrap();
        assert_eq!(verified.sub, "alice");
        assert_eq!(verified.role, AccessRole::Operator);

        // Cookie auth without X-CSRF-Token on POST must fail CSRF check.
        let bad_post = HttpRequest::synthetic(HttpMethod::Post, "/api/v1/sessions")
            .with_header("Host", "127.0.0.1:8080")
            .with_header("Origin", "http://127.0.0.1:8080")
            .with_header("Cookie", format!("{SESSION_COOKIE_NAME}={}", session.token));
        let bad_ctx = RequestContext::new(bad_post, Arc::new(()));
        let principal = mgr.authenticate(&bad_ctx).unwrap().unwrap();
        assert!(mgr.verify_csrf(&bad_ctx, &principal).is_err());

        // With matching X-CSRF-Token header, CSRF check passes.
        let good_post = HttpRequest::synthetic(HttpMethod::Post, "/api/v1/sessions")
            .with_header("Host", "127.0.0.1:8080")
            .with_header("Origin", "http://127.0.0.1:8080")
            .with_header("Cookie", format!("{SESSION_COOKIE_NAME}={}", session.token))
            .with_header("X-CSRF-Token", &session.csrf_token);
        let good_ctx = RequestContext::new(good_post, Arc::new(()));
        assert!(mgr.verify_network_and_origin(&good_ctx).is_ok());
        assert!(mgr.verify_csrf(&good_ctx, &principal).is_ok());

        // DNS rebinding Host must be rejected.
        let rebind = HttpRequest::synthetic(HttpMethod::Get, "/api/v1/sessions")
            .with_header("Host", "attacker.controlled.dns");
        assert!(
            mgr.verify_network_and_origin(&RequestContext::new(rebind, Arc::new(())))
                .is_err()
        );

        // Token revocation blocks future verification.
        mgr.revoke_token(&verified.jti, verified.exp_ms);
        assert!(mgr.verify_hmac_token(&session.token).is_err());
    }
}
