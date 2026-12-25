//! A2A authentication & authorization schemes: API Key (header/query), Basic auth, and
//! HMAC-SHA256 JWT (`HS256`) Bearer verification + scope enforcement.

use std::collections::{BTreeMap, HashMap, HashSet};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD as BASE64_STD, URL_SAFE_NO_PAD};
use hmac::{Hmac, Mac};
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

use crate::a2a_swarm::agent_card::ApiKeyLocation;
use crate::a2a_swarm::error::{A2aError, A2aResult, epoch_ms_now};

type HmacSha256 = Hmac<Sha256>;

/// Authenticated caller identity extracted from incoming HTTP headers or query parameters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthPrincipal {
    /// Subject identifier (e.g., agent ID, service account, or API key label).
    pub subject: String,
    /// Security scheme ID from [`AgentCard::security_schemes`](crate::a2a_swarm::agent_card::AgentCard)
    /// that authenticated this caller.
    pub scheme_id: String,
    /// Granted authorization scopes (e.g., `{"a2a:tasks:write", "a2a:tasks:read"}`).
    pub scopes: HashSet<String>,
    /// Optional issuer claim.
    pub issuer: Option<String>,
}

impl AuthPrincipal {
    /// Anonymous principal used when an A2A server operates without mandatory auth requirements.
    pub fn anonymous() -> Self {
        Self {
            subject: "anonymous".to_owned(),
            scheme_id: "none".to_owned(),
            scopes: HashSet::new(),
            issuer: None,
        }
    }

    /// Returns `true` if this principal possesses every scope in `required` (or wildcard `"*"`).
    pub fn has_scopes(&self, required: &[String]) -> bool {
        if self.scopes.contains("*") {
            return true;
        }
        required.iter().all(|req| self.scopes.contains(req))
    }
}

/// Standard + A2A-specific JWT claims verified by [`HmacJwtCodec`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HmacJwtClaims {
    /// Subject (`sub`) identifying the calling agent or user.
    pub sub: String,
    /// Optional issuer (`iss`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iss: Option<String>,
    /// Optional audience (`aud`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub aud: Option<String>,
    /// Expiration time (`exp`) in UNIX epoch seconds.
    pub exp: i64,
    /// Optional not-before time (`nbf`) in UNIX epoch seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nbf: Option<i64>,
    /// Issued-at time (`iat`) in UNIX epoch seconds.
    #[serde(default)]
    pub iat: i64,
    /// Space-delimited OAuth2 `scope` string.
    #[serde(default, skip_serializing_if = "String::is_empty")]
    pub scope: String,
}

impl HmacJwtClaims {
    /// Creates a signed token claim set valid for `ttl_secs` from now.
    pub fn new_for_ttl(
        subject: impl Into<String>,
        scopes: &[&str],
        ttl_secs: i64,
        issuer: Option<String>,
        audience: Option<String>,
    ) -> Self {
        let now_secs = epoch_ms_now() / 1_000;
        Self {
            sub: subject.into(),
            iss: issuer,
            aud: audience,
            exp: now_secs.saturating_add(ttl_secs),
            nbf: Some(now_secs.saturating_sub(5)),
            iat: now_secs,
            scope: scopes.join(" "),
        }
    }

    /// Parses the space-delimited `scope` claim into a set.
    pub fn parsed_scopes(&self) -> HashSet<String> {
        self.scope
            .split_whitespace()
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .collect()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct JwtHeader {
    alg: String,
    #[serde(default)]
    typ: Option<String>,
}

/// Pure-Rust RFC 7519 `HS256` JWT encoder and constant-time verifier for agent-to-agent Bearer auth.
#[derive(Clone)]
pub struct HmacJwtCodec {
    secret: Vec<u8>,
    expected_issuer: Option<String>,
    expected_audience: Option<String>,
    clock_skew_secs: i64,
}

impl std::fmt::Debug for HmacJwtCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HmacJwtCodec")
            .field("expected_issuer", &self.expected_issuer)
            .field("expected_audience", &self.expected_audience)
            .field("clock_skew_secs", &self.clock_skew_secs)
            .finish_non_exhaustive()
    }
}

impl HmacJwtCodec {
    /// Creates a new `HS256` JWT codec with the shared signing secret.
    pub fn new(secret: impl AsRef<[u8]>) -> Self {
        Self {
            secret: secret.as_ref().to_vec(),
            expected_issuer: None,
            expected_audience: None,
            clock_skew_secs: 30,
        }
    }

    /// Enforces an expected `iss` claim during verification.
    pub fn with_expected_issuer(mut self, issuer: impl Into<String>) -> Self {
        self.expected_issuer = Some(issuer.into());
        self
    }

    /// Enforces an expected `aud` claim during verification.
    pub fn with_expected_audience(mut self, audience: impl Into<String>) -> Self {
        self.expected_audience = Some(audience.into());
        self
    }

    /// Encodes and signs [`HmacJwtClaims`] as a compact `header.payload.signature` JWT string.
    pub fn encode(&self, claims: &HmacJwtClaims) -> A2aResult<String> {
        let header = JwtHeader {
            alg: "HS256".to_owned(),
            typ: Some("JWT".to_owned()),
        };
        let header_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?);
        let payload_b64 = URL_SAFE_NO_PAD.encode(serde_json::to_vec(claims)?);
        let signing_input = format!("{header_b64}.{payload_b64}");

        let mut mac = HmacSha256::new_from_slice(&self.secret)
            .map_err(|err| A2aError::Internal(format!("HMAC init failure: {err}")))?;
        mac.update(signing_input.as_bytes());
        let sig_b64 = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        Ok(format!("{signing_input}.{sig_b64}"))
    }

    /// Verifies signature, algorithm (`HS256` only — rejects `"none"`), expiration, not-before,
    /// issuer, and audience claims at `now_epoch_secs`.
    pub fn verify_at(&self, token: &str, now_epoch_secs: i64) -> A2aResult<HmacJwtClaims> {
        let mut segments = token.trim().split('.');
        let (Some(header_b64), Some(payload_b64), Some(sig_b64), None) = (
            segments.next(),
            segments.next(),
            segments.next(),
            segments.next(),
        ) else {
            return Err(A2aError::AuthenticationRequired(
                "malformed JWT structure: expected 3 dot-separated segments".to_owned(),
            ));
        };

        let header_bytes = URL_SAFE_NO_PAD.decode(header_b64).map_err(|_| {
            A2aError::AuthenticationRequired("invalid base64url in JWT header".to_owned())
        })?;
        let header: JwtHeader = serde_json::from_slice(&header_bytes).map_err(|_| {
            A2aError::AuthenticationRequired("invalid JSON in JWT header".to_owned())
        })?;
        if header.alg != "HS256" {
            return Err(A2aError::AuthenticationRequired(format!(
                "unsupported JWT algorithm `{}`, expected `HS256`",
                header.alg
            )));
        }

        let sig_bytes = URL_SAFE_NO_PAD.decode(sig_b64).map_err(|_| {
            A2aError::AuthenticationRequired("invalid base64url in JWT signature".to_owned())
        })?;
        let signing_input = format!("{header_b64}.{payload_b64}");
        let mut mac = HmacSha256::new_from_slice(&self.secret)
            .map_err(|err| A2aError::Internal(format!("HMAC init failure: {err}")))?;
        mac.update(signing_input.as_bytes());
        mac.verify_slice(&sig_bytes).map_err(|_| {
            A2aError::AuthenticationRequired("JWT HMAC-SHA256 signature mismatch".to_owned())
        })?;

        let payload_bytes = URL_SAFE_NO_PAD.decode(payload_b64).map_err(|_| {
            A2aError::AuthenticationRequired("invalid base64url in JWT claims".to_owned())
        })?;
        let claims: HmacJwtClaims = serde_json::from_slice(&payload_bytes).map_err(|_| {
            A2aError::AuthenticationRequired("invalid JSON in JWT claims".to_owned())
        })?;

        if now_epoch_secs > claims.exp.saturating_add(self.clock_skew_secs) {
            return Err(A2aError::AuthenticationRequired(
                "JWT token has expired".to_owned(),
            ));
        }
        if let Some(nbf) = claims.nbf
            && now_epoch_secs.saturating_add(self.clock_skew_secs) < nbf
        {
            return Err(A2aError::AuthenticationRequired(
                "JWT token is not yet valid (`nbf` in future)".to_owned(),
            ));
        }
        if let Some(expected_iss) = &self.expected_issuer
            && claims.iss.as_deref() != Some(expected_iss.as_str())
        {
            return Err(A2aError::AuthenticationRequired(
                "JWT issuer (`iss`) mismatch".to_owned(),
            ));
        }
        if let Some(expected_aud) = &self.expected_audience
            && claims.aud.as_deref() != Some(expected_aud.as_str())
        {
            return Err(A2aError::AuthenticationRequired(
                "JWT audience (`aud`) mismatch".to_owned(),
            ));
        }

        Ok(claims)
    }

    /// Verifies a JWT against the current system clock.
    pub fn verify(&self, token: &str) -> A2aResult<HmacJwtClaims> {
        self.verify_at(token, epoch_ms_now() / 1_000)
    }
}

/// Configured server-side credential validator corresponding to a security scheme.
#[derive(Debug, Clone)]
pub enum RegisteredAuthenticator {
    /// Static or pre-hashed API keys mapped to `(subject, granted_scopes)`.
    ApiKey {
        /// Header or query parameter name (case-insensitive for headers).
        name: String,
        /// Location (`header`, `query`, `cookie`).
        location: ApiKeyLocation,
        /// Valid raw API keys mapped to `(subject, scopes)`.
        valid_keys: HashMap<String, (String, HashSet<String>)>,
    },
    /// Static Bearer tokens mapped to `(subject, granted_scopes)`.
    StaticBearer {
        /// Valid bearer tokens mapped to `(subject, scopes)`.
        tokens: HashMap<String, (String, HashSet<String>)>,
    },
    /// Cryptographically signed `HS256` JWT Bearer verifier.
    JwtBearer(HmacJwtCodec),
    /// HTTP Basic `username:password` verifier mapped to granted scopes.
    Basic {
        /// Map of `username` -> `(expected_password, scopes)`.
        users: HashMap<String, (String, HashSet<String>)>,
    },
}

/// Multi-scheme server authentication and scope policy enforcer.
#[derive(Debug, Clone, Default)]
pub struct AuthVerifier {
    schemes: BTreeMap<String, RegisteredAuthenticator>,
    /// Disjunctive security policy mirroring `AgentCard.security`:
    /// satisfying ANY map entry in `requirements` authorizes the request.
    requirements: Vec<BTreeMap<String, Vec<String>>>,
    /// Optional per-RPC-method extra scope requirements (e.g., `"tasks/cancel"` -> `["a2a:cancel"]`).
    method_scopes: HashMap<String, Vec<String>>,
}

impl AuthVerifier {
    /// Creates an open verifier that permits unauthenticated requests until schemes are required.
    pub fn permissive() -> Self {
        Self::default()
    }

    /// Registers an authenticator under `scheme_id` and optionally adds a disjunctive requirement.
    pub fn with_scheme(
        mut self,
        scheme_id: impl Into<String>,
        authenticator: RegisteredAuthenticator,
        required_scopes: Option<Vec<String>>,
    ) -> Self {
        let id = scheme_id.into();
        self.schemes.insert(id.clone(), authenticator);
        if let Some(scopes) = required_scopes {
            let mut req = BTreeMap::new();
            req.insert(id, scopes);
            self.requirements.push(req);
        }
        self
    }

    /// Requires specific scopes whenever a given JSON-RPC `method` is invoked.
    pub fn require_method_scopes(
        mut self,
        method: impl Into<String>,
        scopes: Vec<String>,
    ) -> Self {
        self.method_scopes.insert(method.into(), scopes);
        self
    }

    /// Returns `true` if authentication is enforced on incoming RPC calls.
    pub fn is_enforced(&self) -> bool {
        !self.requirements.is_empty()
    }

    /// Authenticates incoming HTTP headers + query parameters and checks required scopes for `method`.
    ///
    /// Note: `headers` keys must be lowercase ASCII (as normalized by the HTTP parser).
    pub fn verify_request(
        &self,
        headers: &HashMap<String, String>,
        query_params: &HashMap<String, String>,
        method: Option<&str>,
    ) -> A2aResult<AuthPrincipal> {
        if self.requirements.is_empty() && self.schemes.is_empty() {
            return Ok(AuthPrincipal::anonymous());
        }

        if self.requirements.is_empty() {
            for (scheme_id, auth) in &self.schemes {
                if let Ok(principal) = authenticate_single(scheme_id, auth, headers, query_params) {
                    self.enforce_method_scopes(&principal, method)?;
                    return Ok(principal);
                }
            }
            return Ok(AuthPrincipal::anonymous());
        }

        let mut last_err: Option<A2aError> = None;

        for req_group in &self.requirements {
            let mut group_principal: Option<AuthPrincipal> = None;
            let mut group_ok = true;

            for (scheme_id, needed_scopes) in req_group {
                let Some(auth) = self.schemes.get(scheme_id) else {
                    group_ok = false;
                    last_err = Some(A2aError::AuthenticationRequired(format!(
                        "security scheme `{scheme_id}` is not configured"
                    )));
                    break;
                };
                match authenticate_single(scheme_id, auth, headers, query_params) {
                    Ok(principal) => {
                        if !principal.has_scopes(needed_scopes) {
                            group_ok = false;
                            last_err = Some(A2aError::AuthorizationDenied(format!(
                                "principal `{}` missing required scopes {:?}",
                                principal.subject, needed_scopes
                            )));
                            break;
                        }
                        group_principal = Some(principal);
                    }
                    Err(err) => {
                        group_ok = false;
                        last_err = Some(err);
                        break;
                    }
                }
            }

            if group_ok && let Some(principal) = group_principal {
                self.enforce_method_scopes(&principal, method)?;
                return Ok(principal);
            }
        }

        Err(last_err.unwrap_or_else(|| {
            A2aError::AuthenticationRequired("missing valid A2A credentials".to_owned())
        }))
    }

    fn enforce_method_scopes(
        &self,
        principal: &AuthPrincipal,
        method: Option<&str>,
    ) -> A2aResult<()> {
        if let Some(m) = method
            && let Some(extra_scopes) = self.method_scopes.get(m)
            && !principal.has_scopes(extra_scopes)
        {
            return Err(A2aError::AuthorizationDenied(format!(
                "principal `{}` lacks scopes {:?} for method `{m}`",
                principal.subject, extra_scopes
            )));
        }
        Ok(())
    }
}

fn authenticate_single(
    scheme_id: &str,
    auth: &RegisteredAuthenticator,
    headers: &HashMap<String, String>,
    query_params: &HashMap<String, String>,
) -> A2aResult<AuthPrincipal> {
    match auth {
        RegisteredAuthenticator::ApiKey {
            name,
            location,
            valid_keys,
        } => {
            let candidate = match location {
                ApiKeyLocation::Header => headers.get(&name.to_ascii_lowercase()).cloned(),
                ApiKeyLocation::Query => query_params.get(name).cloned(),
                ApiKeyLocation::Cookie => headers
                    .get("cookie")
                    .and_then(|raw| extract_cookie_value(raw, name)),
            };
            let key = candidate.ok_or_else(|| {
                A2aError::AuthenticationRequired(format!("missing API key `{name}`"))
            })?;
            let (subject, scopes) = valid_keys.get(key.trim()).ok_or_else(|| {
                A2aError::AuthenticationRequired("invalid API key credential".to_owned())
            })?;
            Ok(AuthPrincipal {
                subject: subject.clone(),
                scheme_id: scheme_id.to_owned(),
                scopes: scopes.clone(),
                issuer: None,
            })
        }
        RegisteredAuthenticator::StaticBearer { tokens } => {
            let raw_token = extract_bearer_token(headers)?;
            let (subject, scopes) = tokens.get(raw_token).ok_or_else(|| {
                A2aError::AuthenticationRequired("unrecognized Bearer token".to_owned())
            })?;
            Ok(AuthPrincipal {
                subject: subject.clone(),
                scheme_id: scheme_id.to_owned(),
                scopes: scopes.clone(),
                issuer: None,
            })
        }
        RegisteredAuthenticator::JwtBearer(codec) => {
            let raw_token = extract_bearer_token(headers)?;
            let claims = codec.verify(raw_token)?;
            Ok(AuthPrincipal {
                subject: claims.sub.clone(),
                scheme_id: scheme_id.to_owned(),
                scopes: claims.parsed_scopes(),
                issuer: claims.iss,
            })
        }
        RegisteredAuthenticator::Basic { users } => {
            let authz = headers.get("authorization").ok_or_else(|| {
                A2aError::AuthenticationRequired("missing Authorization header".to_owned())
            })?;
            let encoded = authz
                .strip_prefix("Basic ")
                .or_else(|| authz.strip_prefix("basic "))
                .ok_or_else(|| {
                    A2aError::AuthenticationRequired("expected Basic authorization".to_owned())
                })?
                .trim();
            let decoded = BASE64_STD.decode(encoded).map_err(|_| {
                A2aError::AuthenticationRequired("invalid base64 in Basic credentials".to_owned())
            })?;
            let cred_str = String::from_utf8(decoded).map_err(|_| {
                A2aError::AuthenticationRequired("non-UTF8 Basic credentials".to_owned())
            })?;
            let (user, pass) = cred_str.split_once(':').ok_or_else(|| {
                A2aError::AuthenticationRequired(
                    "Basic credentials missing `:` separator".to_owned(),
                )
            })?;
            let (expected_pass, scopes) = users.get(user).ok_or_else(|| {
                A2aError::AuthenticationRequired("invalid Basic username or password".to_owned())
            })?;
            if expected_pass != pass {
                return Err(A2aError::AuthenticationRequired(
                    "invalid Basic username or password".to_owned(),
                ));
            }
            Ok(AuthPrincipal {
                subject: user.to_owned(),
                scheme_id: scheme_id.to_owned(),
                scopes: scopes.clone(),
                issuer: None,
            })
        }
    }
}

fn extract_bearer_token(headers: &HashMap<String, String>) -> A2aResult<&str> {
    let authz = headers.get("authorization").ok_or_else(|| {
        A2aError::AuthenticationRequired("missing Authorization Bearer header".to_owned())
    })?;
    authz
        .strip_prefix("Bearer ")
        .or_else(|| authz.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or_else(|| {
            A2aError::AuthenticationRequired("expected `Authorization: Bearer <token>`".to_owned())
        })
}

fn extract_cookie_value(cookie_header: &str, name: &str) -> Option<String> {
    for pair in cookie_header.split(';') {
        if let Some((k, v)) = pair.trim().split_once('=')
            && k.trim() == name
        {
            return Some(v.trim().to_owned());
        }
    }
    None
}

/// Outbound credentials attached by an A2A client when calling peer agents.
#[derive(Debug, Clone)]
pub enum ClientCredentials {
    /// `Authorization: Bearer <token>`.
    Bearer(String),
    /// Custom API key header (e.g., `X-A2A-Key: <secret>`).
    ApiKeyHeader {
        /// HTTP header name.
        header_name: String,
        /// Raw API key string.
        api_key: String,
    },
    /// `Authorization: Basic base64(username:password)`.
    Basic {
        /// Basic auth username.
        username: String,
        /// Basic auth password.
        password: String,
    },
}

impl ClientCredentials {
    /// Injects the configured authentication header into an outbound `reqwest::header::HeaderMap`.
    pub fn apply_headers(&self, headers: &mut HeaderMap) -> A2aResult<()> {
        match self {
            Self::Bearer(token) => {
                let val = HeaderValue::from_str(&format!("Bearer {token}")).map_err(|err| {
                    A2aError::InvalidParams(format!("invalid bearer token header value: {err}"))
                })?;
                headers.insert(AUTHORIZATION, val);
            }
            Self::ApiKeyHeader {
                header_name,
                api_key,
            } => {
                let name = HeaderName::from_bytes(header_name.as_bytes()).map_err(|err| {
                    A2aError::InvalidParams(format!("invalid API key header name: {err}"))
                })?;
                let val = HeaderValue::from_str(api_key).map_err(|err| {
                    A2aError::InvalidParams(format!("invalid API key header value: {err}"))
                })?;
                headers.insert(name, val);
            }
            Self::Basic { username, password } => {
                let encoded = BASE64_STD.encode(format!("{username}:{password}"));
                let val = HeaderValue::from_str(&format!("Basic {encoded}")).map_err(|err| {
                    A2aError::InvalidParams(format!("invalid basic auth header: {err}"))
                })?;
                headers.insert(AUTHORIZATION, val);
            }
        }
        Ok(())
    }
}
