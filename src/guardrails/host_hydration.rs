use std::collections::BTreeMap;

use regex::Regex;
use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::ssrf_guard::{SsrfError, SsrfGuard};
use super::taint_label::TaintLabel;
use super::vault_store::{SessionSecretVault, VaultError};

/// Errors raised when hydrating `<VAULT_TOKEN:id>` placeholders on outbound HTTP or tool requests.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize)]
pub enum HydrationError {
    #[error(transparent)]
    Ssrf(#[from] SsrfError),

    #[error(transparent)]
    Vault(#[from] VaultError),

    #[error(
        "refusing to hydrate `<VAULT_TOKEN:...>` into untrusted-tainted target URL `{url}` (prompt-injection exfiltration defense)"
    )]
    TaintedTargetUrl { url: String },
}

/// Outbound HTTP request template containing `<VAULT_TOKEN:id>` placeholders in headers, query string, or body.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutboundHttpTemplate {
    pub method: String,
    pub url: String,
    pub url_taint: TaintLabel,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
}

/// Result of authorized host-scoped secret hydration ready for transport dispatch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HydratedOutboundRequest {
    pub method: String,
    pub url: String,
    pub target_host: String,
    pub headers: BTreeMap<String, String>,
    pub body: Option<String>,
    pub hydrated_token_ids: Vec<String>,
}

/// Zero-trust outbound proxy gate that selectively replaces `<VAULT_TOKEN:id>` with real secrets
/// ONLY after verifying SSRF safety, URL taint-freedom, HTTPS requirement, and per-token allowed hosts.
pub struct HostScopedHydrator {
    token_re: Regex,
    pub ssrf_guard: SsrfGuard,
}

impl Default for HostScopedHydrator {
    fn default() -> Self {
        Self::new(SsrfGuard::default())
    }
}

impl HostScopedHydrator {
    pub fn new(ssrf_guard: SsrfGuard) -> Self {
        Self {
            token_re: Regex::new(r"<VAULT_TOKEN:([0-9a-fA-F]{16})>")
                .expect("static VAULT_TOKEN regex must compile"),
            ssrf_guard,
        }
    }

    /// Extracts all `<VAULT_TOKEN:id>` IDs referenced inside `text`.
    pub fn find_token_ids(&self, text: &str) -> Vec<String> {
        let mut ids = Vec::new();
        for caps in self.token_re.captures_iter(text) {
            if let Some(m) = caps.get(1) {
                let id = m.as_str().to_ascii_lowercase();
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        ids
    }

    /// Validates `req.url` against `SsrfGuard` and CaMeL URL taint rules, then hydrates any `<VAULT_TOKEN:id>`
    /// placeholders strictly permitted for the destination host.
    pub fn hydrate_http_request(
        &self,
        req: &OutboundHttpTemplate,
        vault: &mut SessionSecretVault,
        now_ms: i64,
    ) -> Result<HydratedOutboundRequest, HydrationError> {
        let parsed = self.ssrf_guard.validate_url(&req.url)?;
        let is_https = parsed.scheme == "https";
        let target_host = parsed.host.to_ascii_lowercase();

        let mut referenced_tokens = self.find_token_ids(&req.url);
        for val in req.headers.values() {
            for id in self.find_token_ids(val) {
                if !referenced_tokens.contains(&id) {
                    referenced_tokens.push(id);
                }
            }
        }
        if let Some(body) = &req.body {
            for id in self.find_token_ids(body) {
                if !referenced_tokens.contains(&id) {
                    referenced_tokens.push(id);
                }
            }
        }

        // If ANY vault secret is being hydrated, the destination URL itself must NOT be chosen by untrusted external taint!
        if !referenced_tokens.is_empty() && req.url_taint.is_tainted_untrusted() {
            return Err(HydrationError::TaintedTargetUrl {
                url: req.url.clone(),
            });
        }

        // Pre-authorize and resolve all referenced tokens atomically before mutating output buffers
        let mut resolved_map = BTreeMap::new();
        for id in &referenced_tokens {
            let secret = vault.hydrate_for_host(id, &target_host, is_https, now_ms)?;
            resolved_map.insert(id.clone(), secret);
        }

        let hydrated_url = self.replace_with_map(&req.url, &resolved_map);
        let mut hydrated_headers = BTreeMap::new();
        for (k, v) in &req.headers {
            hydrated_headers.insert(k.clone(), self.replace_with_map(v, &resolved_map));
        }
        let hydrated_body = req
            .body
            .as_ref()
            .map(|b| self.replace_with_map(b, &resolved_map));

        Ok(HydratedOutboundRequest {
            method: req.method.clone(),
            url: hydrated_url,
            target_host,
            headers: hydrated_headers,
            body: hydrated_body,
            hydrated_token_ids: referenced_tokens,
        })
    }

    fn replace_with_map(&self, input: &str, resolved: &BTreeMap<String, String>) -> String {
        if resolved.is_empty() {
            return input.to_string();
        }
        let mut out = String::with_capacity(input.len());
        let mut last = 0usize;
        for caps in self.token_re.captures_iter(input) {
            let Some(whole) = caps.get(0) else {
                continue;
            };
            let Some(id_match) = caps.get(1) else {
                continue;
            };
            out.push_str(&input[last..whole.start()]);
            let id = id_match.as_str().to_ascii_lowercase();
            if let Some(secret) = resolved.get(&id) {
                out.push_str(secret);
            } else {
                out.push_str(whole.as_str());
            }
            last = whole.end();
        }
        out.push_str(&input[last..]);
        out
    }
}
