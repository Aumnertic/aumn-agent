use std::collections::{BTreeMap, BTreeSet};

use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;
use thiserror::Error;
use uuid::Uuid;

type HmacSha256 = Hmac<Sha256>;

/// Errors returned by `SessionSecretVault` during sealing, lookup, or hydration authorization.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum VaultError {
    #[error("unknown or purged vault token `{token_id}`")]
    UnknownToken { token_id: String },

    #[error("vault token `{token_id}` expired at {expires_at_ms}ms (now {now_ms}ms)")]
    TokenExpired {
        token_id: String,
        expires_at_ms: i64,
        now_ms: i64,
    },

    #[error("vault token `{token_id}` exhausted its maximum hydration quota ({max_uses})")]
    HydrationQuotaExhausted { token_id: String, max_uses: u32 },

    #[error("vault integrity tag verification failed for `{token_id}`")]
    AuthenticationFailed { token_id: String },

    #[error("target host `{target_host}` is not authorized to hydrate `<VAULT_TOKEN:{token_id}>`")]
    UnauthorizedTargetHost {
        token_id: String,
        target_host: String,
    },
}

/// Host & transport authorization policy attached to a vaulted secret entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultHydrationScope {
    /// Allowed exact domain names (`api.github.com`) or subdomain patterns (`*.amazonaws.com`). Empty = deny all outbound network hydration!
    pub allowed_hosts: BTreeSet<String>,
    pub require_https: bool,
    pub max_hydrations: u32,
    pub expires_at_ms: Option<i64>,
}

impl VaultHydrationScope {
    pub fn no_network_hydration() -> Self {
        Self {
            allowed_hosts: BTreeSet::new(),
            require_https: true,
            max_hydrations: 0,
            expires_at_ms: None,
        }
    }

    pub fn for_hosts<I, S>(hosts: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            allowed_hosts: hosts
                .into_iter()
                .map(|s| s.into().to_ascii_lowercase())
                .collect(),
            require_https: true,
            max_hydrations: 64,
            expires_at_ms: None,
        }
    }

    pub fn with_ttl_until(mut self, expires_at_ms: i64) -> Self {
        self.expires_at_ms = Some(expires_at_ms);
        self
    }

    pub fn with_max_hydrations(mut self, max_hydrations: u32) -> Self {
        self.max_hydrations = max_hydrations;
        self
    }

    pub fn matches_host(&self, host: &str) -> bool {
        let lower = host.trim_end_matches('.').to_ascii_lowercase();
        if lower.is_empty() {
            return false;
        }
        self.allowed_hosts.iter().any(|pattern| {
            if let Some(suffix) = pattern.strip_prefix("*.") {
                lower != suffix && lower.ends_with(&format!(".{suffix}"))
            } else {
                lower == *pattern
            }
        })
    }
}

/// Encrypted in-memory vault entry (plaintext is never stored directly in struct fields; sealed with per-entry HMAC-SHA256 CTR keystream).
#[derive(Clone)]
struct SealedVaultEntry {
    token_id: String,
    category_label: String,
    nonce: [u8; 16],
    ciphertext: Vec<u8>,
    auth_tag: [u8; 32],
    scope: VaultHydrationScope,
    hydration_count: u32,
}

impl Drop for SealedVaultEntry {
    fn drop(&mut self) {
        // Best-effort zeroization of sealed ciphertext & nonce on drop in 100% safe Rust
        for b in &mut self.ciphertext {
            *b = 0;
        }
        self.nonce.fill(0);
        self.auth_tag.fill(0);
    }
}

/// Summary metadata for a vaulted token safe to expose in audit trails without revealing secret bytes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultEntryMetadata {
    pub token_id: String,
    pub placeholder: String,
    pub category_label: String,
    pub allowed_hosts: BTreeSet<String>,
    pub hydration_count: u32,
    pub max_hydrations: u32,
    pub expires_at_ms: Option<i64>,
}

/// Session-scoped reversible secret vault minting `<VAULT_TOKEN:id>` placeholders for the LLM
/// with keyed HMAC deduplication and HMAC-SHA256-CTR authenticated memory sealing.
pub struct SessionSecretVault {
    master_key: [u8; 32],
    dedup_index: BTreeMap<[u8; 32], String>,
    entries: BTreeMap<String, SealedVaultEntry>,
}

impl Drop for SessionSecretVault {
    fn drop(&mut self) {
        self.master_key.fill(0);
    }
}

impl Default for SessionSecretVault {
    fn default() -> Self {
        Self::with_ephemeral_key()
    }
}

impl SessionSecretVault {
    pub fn new(master_key: [u8; 32]) -> Self {
        Self {
            master_key,
            dedup_index: BTreeMap::new(),
            entries: BTreeMap::new(),
        }
    }

    pub fn with_ephemeral_key() -> Self {
        let mut key = [0u8; 32];
        key[..16].copy_from_slice(Uuid::new_v4().as_bytes());
        key[16..].copy_from_slice(Uuid::new_v4().as_bytes());
        Self::new(key)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Formats canonical placeholder `<VAULT_TOKEN:id>`.
    pub fn format_placeholder(token_id: &str) -> String {
        format!("<VAULT_TOKEN:{token_id}>")
    }

    /// Stores `plaintext_secret` in the vault (deduplicating identical secrets within the same session)
    /// and returns its `<VAULT_TOKEN:id>` placeholder string.
    pub fn seal_secret(
        &mut self,
        plaintext_secret: &str,
        category_label: impl Into<String>,
        scope: VaultHydrationScope,
    ) -> String {
        let dedup_digest = self.hmac_tag(b"dedup", plaintext_secret.as_bytes());
        if let Some(existing_id) = self.dedup_index.get(&dedup_digest).cloned()
            && let Some(entry) = self.entries.get_mut(&existing_id)
        {
            // Union any newly authorized hosts onto the existing session token
            for h in scope.allowed_hosts {
                entry.scope.allowed_hosts.insert(h);
            }
            if scope.max_hydrations > entry.scope.max_hydrations {
                entry.scope.max_hydrations = scope.max_hydrations;
            }
            return Self::format_placeholder(&existing_id);
        }

        let token_id = hex_encode(&dedup_digest[..8]);
        let mut nonce = [0u8; 16];
        nonce.copy_from_slice(Uuid::new_v4().as_bytes());

        let ciphertext = self.xor_keystream(&token_id, &nonce, plaintext_secret.as_bytes());
        let auth_tag = self.compute_entry_mac(&token_id, &nonce, &ciphertext);

        let entry = SealedVaultEntry {
            token_id: token_id.clone(),
            category_label: category_label.into(),
            nonce,
            ciphertext,
            auth_tag,
            scope,
            hydration_count: 0,
        };
        self.dedup_index.insert(dedup_digest, token_id.clone());
        self.entries.insert(token_id.clone(), entry);
        Self::format_placeholder(&token_id)
    }

    /// Authorizes and unseals `<VAULT_TOKEN:token_id>` exclusively for `target_host` over `is_https` at `now_ms`.
    pub fn hydrate_for_host(
        &mut self,
        token_id: &str,
        target_host: &str,
        is_https: bool,
        now_ms: i64,
    ) -> Result<String, VaultError> {
        let master_key = self.master_key;
        let entry = self
            .entries
            .get_mut(token_id)
            .ok_or_else(|| VaultError::UnknownToken {
                token_id: token_id.to_string(),
            })?;

        if let Some(exp) = entry.scope.expires_at_ms
            && now_ms > exp
        {
            return Err(VaultError::TokenExpired {
                token_id: token_id.to_string(),
                expires_at_ms: exp,
                now_ms,
            });
        }
        if entry.scope.require_https && !is_https {
            return Err(VaultError::UnauthorizedTargetHost {
                token_id: token_id.to_string(),
                target_host: format!("insecure-http://{target_host}"),
            });
        }
        if !entry.scope.matches_host(target_host) {
            return Err(VaultError::UnauthorizedTargetHost {
                token_id: token_id.to_string(),
                target_host: target_host.to_string(),
            });
        }
        if entry.hydration_count >= entry.scope.max_hydrations {
            return Err(VaultError::HydrationQuotaExhausted {
                token_id: token_id.to_string(),
                max_uses: entry.scope.max_hydrations,
            });
        }

        let expected_mac = compute_mac_with_key(
            &master_key,
            &entry.token_id,
            &entry.nonce,
            &entry.ciphertext,
        );
        if !constant_time_eq(&entry.auth_tag, &expected_mac) {
            return Err(VaultError::AuthenticationFailed {
                token_id: token_id.to_string(),
            });
        }

        let plain_bytes = xor_keystream_with_key(
            &master_key,
            &entry.token_id,
            &entry.nonce,
            &entry.ciphertext,
        );
        let plaintext = String::from_utf8(plain_bytes).map_err(|_| VaultError::AuthenticationFailed {
            token_id: token_id.to_string(),
        })?;
        entry.hydration_count += 1;
        Ok(plaintext)
    }

    /// Grants an additional authorized host to an existing vault token (e.g., after explicit HITL user confirmation).
    pub fn authorize_additional_host(&mut self, token_id: &str, host: impl Into<String>) -> Result<(), VaultError> {
        let entry = self
            .entries
            .get_mut(token_id)
            .ok_or_else(|| VaultError::UnknownToken {
                token_id: token_id.to_string(),
            })?;
        entry
            .scope
            .allowed_hosts
            .insert(host.into().to_ascii_lowercase());
        if entry.scope.max_hydrations == 0 {
            entry.scope.max_hydrations = 16;
        }
        Ok(())
    }

    pub fn metadata(&self, token_id: &str) -> Option<VaultEntryMetadata> {
        let e = self.entries.get(token_id)?;
        Some(VaultEntryMetadata {
            token_id: e.token_id.clone(),
            placeholder: Self::format_placeholder(&e.token_id),
            category_label: e.category_label.clone(),
            allowed_hosts: e.scope.allowed_hosts.clone(),
            hydration_count: e.hydration_count,
            max_hydrations: e.scope.max_hydrations,
            expires_at_ms: e.scope.expires_at_ms,
        })
    }

    /// Immediately wipes and removes a single token or all expired tokens.
    pub fn revoke_token(&mut self, token_id: &str) -> bool {
        self.dedup_index.retain(|_, v| v != token_id);
        self.entries.remove(token_id).is_some()
    }

    pub fn purge_expired(&mut self, now_ms: i64) -> usize {
        let expired_ids: Vec<String> = self
            .entries
            .values()
            .filter_map(|e| {
                e.scope
                    .expires_at_ms
                    .filter(|&exp| now_ms > exp)
                    .map(|_| e.token_id.clone())
            })
            .collect();
        let count = expired_ids.len();
        for id in expired_ids {
            self.revoke_token(&id);
        }
        count
    }

    fn hmac_tag(&self, domain: &[u8], data: &[u8]) -> [u8; 32] {
        let mut mac = HmacSha256::new_from_slice(&self.master_key)
            .expect("HMAC-SHA256 accepts 32-byte key");
        mac.update(domain);
        mac.update(b":");
        mac.update(data);
        let res = mac.finalize().into_bytes();
        let mut out = [0u8; 32];
        out.copy_from_slice(&res);
        out
    }

    fn xor_keystream(&self, token_id: &str, nonce: &[u8; 16], data: &[u8]) -> Vec<u8> {
        xor_keystream_with_key(&self.master_key, token_id, nonce, data)
    }

    fn compute_entry_mac(&self, token_id: &str, nonce: &[u8; 16], ciphertext: &[u8]) -> [u8; 32] {
        compute_mac_with_key(&self.master_key, token_id, nonce, ciphertext)
    }
}

fn xor_keystream_with_key(
    master_key: &[u8; 32],
    token_id: &str,
    nonce: &[u8; 16],
    data: &[u8],
) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut counter: u64 = 0;
    let mut offset = 0usize;
    while offset < data.len() {
        let mut mac =
            HmacSha256::new_from_slice(master_key).expect("HMAC-SHA256 accepts 32-byte key");
        mac.update(b"ctr-stream:");
        mac.update(token_id.as_bytes());
        mac.update(nonce);
        mac.update(&counter.to_be_bytes());
        let block = mac.finalize().into_bytes();
        let take = (data.len() - offset).min(32);
        for i in 0..take {
            out.push(data[offset + i] ^ block[i]);
        }
        offset += take;
        counter += 1;
    }
    out
}

fn compute_mac_with_key(
    master_key: &[u8; 32],
    token_id: &str,
    nonce: &[u8; 16],
    ciphertext: &[u8],
) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(master_key).expect("HMAC-SHA256 accepts 32-byte key");
    mac.update(b"seal-auth:");
    mac.update(token_id.as_bytes());
    mac.update(nonce);
    mac.update(ciphertext);
    let res = mac.finalize().into_bytes();
    let mut out = [0u8; 32];
    out.copy_from_slice(&res);
    out
}

fn hex_encode(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}
