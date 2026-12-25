use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::RiskSeverity;
use super::crypto_material::CryptoMaterialScanner;
use super::dlp_policy::{
    DlpChannelProfile, DlpFindingCategory, DlpPolicyConfig, RawDlpSpan, RedactionStrategy,
    resolve_non_overlapping_spans,
};
use super::entropy::EntropyScanner;
use super::pii_detectors::PiiScanner;
use super::token_detectors::StructuredTokenScanner;
use super::vault_store::{SessionSecretVault, VaultHydrationScope};

/// Error raised when a DLP policy configured with `HardBlockTransfer` detects forbidden secrets/PII.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[error("DLP policy hard-blocked transfer containing {count} sensitive finding(s) (highest severity: {max_severity:?})")]
pub struct DlpTransferBlockedError {
    pub count: usize,
    pub max_severity: RiskSeverity,
    pub categories: Vec<String>,
}

/// Record of a single redaction applied inside a text, JSON object, or HTTP header map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppliedRedaction {
    pub start: usize,
    pub end: usize,
    pub category: DlpFindingCategory,
    pub severity: RiskSeverity,
    pub replacement: String,
    pub vault_token_id: Option<String>,
}

/// Result of running `DlpPipeline::redact_text`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlpRedactionOutcome {
    pub redacted_text: String,
    pub findings: Vec<AppliedRedaction>,
    pub max_severity: RiskSeverity,
}

impl DlpRedactionOutcome {
    pub fn had_findings(&self) -> bool {
        !self.findings.is_empty()
    }
}

/// Cumulative telemetry counters tracked by a `DlpPipeline` instance.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DlpTelemetryStats {
    pub payloads_inspected: u64,
    pub api_tokens_redacted: u64,
    pub crypto_keys_redacted: u64,
    pub high_entropy_redacted: u64,
    pub pii_spans_redacted: u64,
    pub sensitive_fields_redacted: u64,
    pub transfers_blocked: u64,
}

const SENSITIVE_FIELD_NAMES: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "client_secret",
    "api_key",
    "apikey",
    "access_token",
    "refresh_token",
    "id_token",
    "private_key",
    "signing_key",
    "webhook_secret",
    "authorization",
    "proxy-authorization",
    "cookie",
    "set-cookie",
    "x-api-key",
    "x-auth-token",
];

/// Real-time multi-detector DLP & Secret Redaction Pipeline orchestrating structured token scanners,
/// cryptographic key parsers, Luhn/IBAN/ID checksum PII recognizers, Shannon entropy detectors,
/// recursive JSON/HTTP-header walkers, and `SessionSecretVault` `<VAULT_TOKEN:id>` minting.
pub struct DlpPipeline {
    pub policy: DlpPolicyConfig,
    pub token_scanner: StructuredTokenScanner,
    pub crypto_scanner: CryptoMaterialScanner,
    pub pii_scanner: PiiScanner,
    pub entropy_scanner: EntropyScanner,
    pub stats: DlpTelemetryStats,
}

impl Default for DlpPipeline {
    fn default() -> Self {
        Self::for_profile(DlpChannelProfile::LlmPromptContext)
    }
}

impl DlpPipeline {
    pub fn for_profile(profile: DlpChannelProfile) -> Self {
        Self::new(DlpPolicyConfig::for_profile(profile))
    }

    pub fn new(policy: DlpPolicyConfig) -> Self {
        Self {
            policy,
            token_scanner: StructuredTokenScanner::new(),
            crypto_scanner: CryptoMaterialScanner::new(),
            pii_scanner: PiiScanner::new(),
            entropy_scanner: EntropyScanner::default(),
            stats: DlpTelemetryStats::default(),
        }
    }

    /// Scans `input` across all enabled detectors, resolves overlapping spans, and replaces matches
    /// with `<VAULT_TOKEN:id>` (when `vault` is provided and strategy is `ReversibleVaultToken`) or irreversible masks.
    pub fn redact_text(
        &mut self,
        input: &str,
        mut vault: Option<&mut SessionSecretVault>,
    ) -> Result<DlpRedactionOutcome, DlpTransferBlockedError> {
        self.stats.payloads_inspected += 1;
        let candidates = self.collect_raw_spans(input);
        let resolved = resolve_non_overlapping_spans(candidates);

        if resolved.is_empty() {
            return Ok(DlpRedactionOutcome {
                redacted_text: input.to_string(),
                findings: Vec::new(),
                max_severity: RiskSeverity::Info,
            });
        }

        let mut max_severity = RiskSeverity::Info;
        let mut blocked_categories = Vec::new();
        for span in &resolved {
            if span.severity > max_severity {
                max_severity = span.severity;
            }
            if self.policy.strategy_for(&span.category) == RedactionStrategy::HardBlockTransfer {
                blocked_categories.push(span.category.short_tag());
            }
        }

        if !blocked_categories.is_empty() {
            self.stats.transfers_blocked += 1;
            return Err(DlpTransferBlockedError {
                count: blocked_categories.len(),
                max_severity,
                categories: blocked_categories,
            });
        }

        let mut out = String::with_capacity(input.len());
        let mut cursor = 0usize;
        let mut findings = Vec::with_capacity(resolved.len());

        for span in resolved {
            out.push_str(&input[cursor..span.start]);
            let strategy = self.policy.strategy_for(&span.category);
            self.bump_category_stat(&span.category);

            let (replacement, vault_token_id) =
                if strategy == RedactionStrategy::ReversibleVaultToken
                    && let Some(v) = vault.as_deref_mut()
                {
                    let scope = if span.default_authorized_hosts.is_empty() {
                        VaultHydrationScope::no_network_hydration()
                    } else {
                        VaultHydrationScope::for_hosts(span.default_authorized_hosts.iter().cloned())
                    };
                    let placeholder =
                        v.seal_secret(&span.raw_secret, span.category.short_tag(), scope);
                    let id = placeholder
                        .strip_prefix("<VAULT_TOKEN:")
                        .and_then(|s| s.strip_suffix('>'))
                        .map(str::to_string);
                    (placeholder, id)
                } else {
                    (
                        self.policy.format_irreversible_replacement(&span, strategy),
                        None,
                    )
                };

            out.push_str(&replacement);
            findings.push(AppliedRedaction {
                start: span.start,
                end: span.end,
                category: span.category,
                severity: span.severity,
                replacement,
                vault_token_id,
            });
            cursor = span.end;
        }
        out.push_str(&input[cursor..]);

        Ok(DlpRedactionOutcome {
            redacted_text: out,
            findings,
            max_severity,
        })
    }

    /// Recursively walks a `serde_json::Value` tree, redacting both key-triggered secret fields
    /// (e.g. `"password"`, `"client_secret"`, `"authorization"`) and structured/entropy secrets embedded inside strings.
    pub fn redact_json_value(
        &mut self,
        value: &serde_json::Value,
        mut vault: Option<&mut SessionSecretVault>,
    ) -> Result<(serde_json::Value, Vec<AppliedRedaction>), DlpTransferBlockedError> {
        let mut all_findings = Vec::new();
        let transformed = self.redact_json_rec(value, None, &mut vault, &mut all_findings, 0)?;
        Ok((transformed, all_findings))
    }

    /// Redacts sensitive HTTP headers (`Authorization`, `Cookie`, `Set-Cookie`, `X-Api-Key`, etc.) plus embedded tokens in any header value.
    pub fn redact_http_headers(
        &mut self,
        headers: &BTreeMap<String, String>,
        mut vault: Option<&mut SessionSecretVault>,
    ) -> Result<(BTreeMap<String, String>, Vec<AppliedRedaction>), DlpTransferBlockedError> {
        let mut out = BTreeMap::new();
        let mut findings = Vec::new();

        for (name, val) in headers {
            if is_sensitive_key_name(name) && !val.trim().is_empty() && !val.contains("<VAULT_TOKEN:")
            {
                let (scheme_prefix, secret_part) = split_auth_scheme_prefix(val);
                let cat = DlpFindingCategory::SensitiveFieldValue(name.to_ascii_lowercase());
                let strategy = self.policy.strategy_for(&cat);
                if strategy == RedactionStrategy::HardBlockTransfer {
                    self.stats.transfers_blocked += 1;
                    return Err(DlpTransferBlockedError {
                        count: 1,
                        max_severity: RiskSeverity::Critical,
                        categories: vec![cat.short_tag()],
                    });
                }
                self.stats.sensitive_fields_redacted += 1;
                let (rep, token_id) = if strategy == RedactionStrategy::ReversibleVaultToken
                    && let Some(v) = vault.as_deref_mut()
                {
                    let ph = v.seal_secret(
                        secret_part,
                        cat.short_tag(),
                        VaultHydrationScope::no_network_hydration(),
                    );
                    let id = ph
                        .strip_prefix("<VAULT_TOKEN:")
                        .and_then(|s| s.strip_suffix('>'))
                        .map(str::to_string);
                    (ph, id)
                } else {
                    let raw_span = RawDlpSpan {
                        start: 0,
                        end: secret_part.len(),
                        category: cat.clone(),
                        severity: RiskSeverity::Critical,
                        priority: 100,
                        raw_secret: secret_part.to_string(),
                        default_authorized_hosts: Vec::new(),
                    };
                    (
                        self.policy
                            .format_irreversible_replacement(&raw_span, strategy),
                        None,
                    )
                };
                let formatted = if scheme_prefix.is_empty() {
                    rep.clone()
                } else {
                    format!("{scheme_prefix} {rep}")
                };
                out.insert(name.clone(), formatted);
                findings.push(AppliedRedaction {
                    start: 0,
                    end: val.len(),
                    category: cat,
                    severity: RiskSeverity::Critical,
                    replacement: rep,
                    vault_token_id: token_id,
                });
            } else {
                let res = self.redact_text(val, vault.as_deref_mut())?;
                out.insert(name.clone(), res.redacted_text);
                findings.extend(res.findings);
            }
        }
        Ok((out, findings))
    }

    fn redact_json_rec(
        &mut self,
        value: &serde_json::Value,
        parent_key: Option<&str>,
        vault: &mut Option<&mut SessionSecretVault>,
        findings: &mut Vec<AppliedRedaction>,
        depth: usize,
    ) -> Result<serde_json::Value, DlpTransferBlockedError> {
        if depth > 24 {
            return Ok(value.clone());
        }
        match value {
            serde_json::Value::String(s) => {
                if let Some(key) = parent_key
                    && is_sensitive_key_name(key)
                    && !s.is_empty()
                    && !s.contains("<VAULT_TOKEN:")
                    && !self.policy.allowlisted_literals.contains(s)
                {
                    let cat = DlpFindingCategory::SensitiveFieldValue(key.to_ascii_lowercase());
                    let strategy = self.policy.strategy_for(&cat);
                    if strategy == RedactionStrategy::HardBlockTransfer {
                        self.stats.transfers_blocked += 1;
                        return Err(DlpTransferBlockedError {
                            count: 1,
                            max_severity: RiskSeverity::High,
                            categories: vec![cat.short_tag()],
                        });
                    }
                    self.stats.sensitive_fields_redacted += 1;
                    let (rep, token_id) = if strategy == RedactionStrategy::ReversibleVaultToken
                        && let Some(v) = vault.as_deref_mut()
                    {
                        let ph = v.seal_secret(
                            s,
                            cat.short_tag(),
                            VaultHydrationScope::no_network_hydration(),
                        );
                        let id = ph
                            .strip_prefix("<VAULT_TOKEN:")
                            .and_then(|x| x.strip_suffix('>'))
                            .map(str::to_string);
                        (ph, id)
                    } else {
                        let raw_span = RawDlpSpan {
                            start: 0,
                            end: s.len(),
                            category: cat.clone(),
                            severity: RiskSeverity::High,
                            priority: 95,
                            raw_secret: s.clone(),
                            default_authorized_hosts: Vec::new(),
                        };
                        (
                            self.policy
                                .format_irreversible_replacement(&raw_span, strategy),
                            None,
                        )
                    };
                    findings.push(AppliedRedaction {
                        start: 0,
                        end: s.len(),
                        category: cat,
                        severity: RiskSeverity::High,
                        replacement: rep.clone(),
                        vault_token_id: token_id,
                    });
                    return Ok(serde_json::Value::String(rep));
                }
                let res = self.redact_text(s, vault.as_deref_mut())?;
                findings.extend(res.findings);
                Ok(serde_json::Value::String(res.redacted_text))
            }
            serde_json::Value::Array(arr) => {
                let mut out = Vec::with_capacity(arr.len());
                for item in arr {
                    out.push(self.redact_json_rec(item, None, vault, findings, depth + 1)?);
                }
                Ok(serde_json::Value::Array(out))
            }
            serde_json::Value::Object(map) => {
                let mut out = serde_json::Map::with_capacity(map.len());
                for (k, v) in map {
                    let redacted_v =
                        self.redact_json_rec(v, Some(k.as_str()), vault, findings, depth + 1)?;
                    out.insert(k.clone(), redacted_v);
                }
                Ok(serde_json::Value::Object(out))
            }
            other => Ok(other.clone()),
        }
    }

    fn collect_raw_spans(&self, text: &str) -> Vec<RawDlpSpan> {
        let mut spans = Vec::new();

        // Priority 100: Structured provider tokens (AWS, GCP, GitHub, Slack, Telegram, OpenAI, Anthropic, DB URIs)
        for hit in self.token_scanner.scan(text) {
            if self.policy.allowlisted_literals.contains(&hit.secret_value) {
                continue;
            }
            spans.push(RawDlpSpan {
                start: hit.start,
                end: hit.end,
                category: DlpFindingCategory::ApiToken(format!("{:?}", hit.provider)),
                severity: hit.severity,
                priority: 100,
                raw_secret: hit.secret_value,
                default_authorized_hosts: hit
                    .provider
                    .default_authorized_hosts()
                    .iter()
                    .map(|h| (*h).to_string())
                    .collect(),
            });
        }

        // Priority 95: Cryptographic material (JWTs, PEM/OpenSSH/PGP private keys, Age secret keys)
        for hit in self.crypto_scanner.scan(text) {
            let slice = &text[hit.start..hit.end];
            if self.policy.allowlisted_literals.contains(slice) {
                continue;
            }
            spans.push(RawDlpSpan {
                start: hit.start,
                end: hit.end,
                category: DlpFindingCategory::CryptographicKey(format!("{:?}", hit.kind)),
                severity: hit.severity,
                priority: 95,
                raw_secret: slice.to_string(),
                default_authorized_hosts: Vec::new(),
            });
        }

        // Priority 80: Checksum-verified PII (Luhn payment cards, ISO-13616 IBANs, SSNs, ABA, CN ID, email, phone)
        if self.policy.enable_pii_scanner {
            for hit in self.pii_scanner.scan(text) {
                if self.policy.allowlisted_literals.contains(&hit.matched_text) {
                    continue;
                }
                spans.push(RawDlpSpan {
                    start: hit.start,
                    end: hit.end,
                    category: DlpFindingCategory::PersonalData(format!("{:?}", hit.kind)),
                    severity: hit.severity,
                    priority: 80,
                    raw_secret: hit.matched_text,
                    default_authorized_hosts: Vec::new(),
                });
            }
        }

        // Priority 60: Character-class Shannon entropy secret fallback
        if self.policy.enable_entropy_scanner {
            for hit in self.entropy_scanner.scan(text) {
                if self.policy.allowlisted_literals.contains(&hit.token)
                    || hit.token.contains("VAULT_TOKEN")
                {
                    continue;
                }
                spans.push(RawDlpSpan {
                    start: hit.start,
                    end: hit.end,
                    category: DlpFindingCategory::HighEntropySecret,
                    severity: if hit.context_boosted {
                        RiskSeverity::High
                    } else {
                        RiskSeverity::Medium
                    },
                    priority: 60,
                    raw_secret: hit.token,
                    default_authorized_hosts: Vec::new(),
                });
            }
        }

        spans
    }

    fn bump_category_stat(&mut self, category: &DlpFindingCategory) {
        match category {
            DlpFindingCategory::ApiToken(_) => self.stats.api_tokens_redacted += 1,
            DlpFindingCategory::CryptographicKey(_) => self.stats.crypto_keys_redacted += 1,
            DlpFindingCategory::HighEntropySecret => self.stats.high_entropy_redacted += 1,
            DlpFindingCategory::PersonalData(_) => self.stats.pii_spans_redacted += 1,
            DlpFindingCategory::SensitiveFieldValue(_) => self.stats.sensitive_fields_redacted += 1,
        }
    }
}

/// Sliding-window streaming DLP redactor that holds back a trailing lookahead tail across SSE token chunks
/// so a secret split across two streaming chunks (`"ghp_1234..."` + `"...5678"`) is never leaked prematurely.
pub struct StreamingDlpRedactor {
    holdback_bytes: usize,
    buffer: String,
}

impl StreamingDlpRedactor {
    pub fn new(holdback_bytes: usize) -> Self {
        Self {
            holdback_bytes: holdback_bytes.max(64),
            buffer: String::new(),
        }
    }

    /// Feeds a new SSE/token chunk, returning the prefix guaranteed safe to emit immediately.
    pub fn push_chunk(
        &mut self,
        chunk: &str,
        pipeline: &mut DlpPipeline,
        vault: Option<&mut SessionSecretVault>,
    ) -> Result<String, DlpTransferBlockedError> {
        self.buffer.push_str(chunk);
        let outcome = pipeline.redact_text(&self.buffer, vault)?;
        self.buffer = outcome.redacted_text;

        if self.buffer.len() <= self.holdback_bytes {
            return Ok(String::new());
        }

        // Split at a clean whitespace boundary prior to `len - holdback_bytes` so partial tokens stay buffered
        let target_cut = self.buffer.len() - self.holdback_bytes;
        let mut safe_cut = target_cut;
        while safe_cut < self.buffer.len() && !self.buffer.is_char_boundary(safe_cut) {
            safe_cut += 1;
        }
        if let Some(ws_pos) = self.buffer[..safe_cut].rfind(char::is_whitespace) {
            safe_cut = ws_pos + 1;
        }

        let emitted = self.buffer[..safe_cut].to_string();
        self.buffer.drain(..safe_cut);
        Ok(emitted)
    }

    /// Flushes any remaining buffered bytes at end-of-stream after a final DLP pass.
    pub fn finish(
        mut self,
        pipeline: &mut DlpPipeline,
        vault: Option<&mut SessionSecretVault>,
    ) -> Result<String, DlpTransferBlockedError> {
        if self.buffer.is_empty() {
            return Ok(String::new());
        }
        let outcome = pipeline.redact_text(&self.buffer, vault)?;
        self.buffer.clear();
        Ok(outcome.redacted_text)
    }
}

fn is_sensitive_key_name(key: &str) -> bool {
    let lower = key.trim().to_ascii_lowercase();
    SENSITIVE_FIELD_NAMES.iter().any(|&s| lower == s)
        || lower.ends_with("_secret")
        || lower.ends_with("_password")
        || lower.ends_with("_api_key")
        || lower.ends_with("_private_key")
}

fn split_auth_scheme_prefix(header_val: &str) -> (&str, &str) {
    let trimmed = header_val.trim();
    if let Some((scheme, rest)) = trimmed.split_once(' ')
        && matches!(
            scheme.to_ascii_lowercase().as_str(),
            "bearer" | "basic" | "token" | "bot" | "digest"
        )
    {
        return (scheme, rest.trim());
    }
    ("", trimmed)
}
