//! Content-addressed Idempotency Ledger & In-Flight Deduplication Guard.
//!
//! Guarantees at-most-once side-effect execution across retried tool calls, webhook deliveries,
//! and outbox replays while detecting idempotency-key misuse (reusing the same `idempotency_key`
//! with a different canonical JSON payload fingerprint!).

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use super::{ReliabilityClock, default_clock};

/// Configuration for [`IdempotencyLedger`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdempotencyConfig {
    /// How long an in-flight execution lease remains valid before a crashed worker's claim can be taken over.
    pub in_flight_lease: Duration,
    /// How long completed receipts remain cached for deduplication.
    pub completed_ttl: Duration,
    /// Maximum entries retained in memory before LRU/TTL eviction sweeps oldest completed receipts.
    pub max_entries: usize,
}

impl Default for IdempotencyConfig {
    fn default() -> Self {
        Self {
            in_flight_lease: Duration::from_secs(60),
            completed_ttl: Duration::from_secs(3600),
            max_entries: 4096,
        }
    }
}

/// Computes a deterministic SHA-256 hex digest of a JSON value with object keys sorted
/// recursively (`BTreeMap` order in `serde_json` canonical formatter) so semantically identical
/// JSON objects produce the exact same fingerprint regardless of wire key order.
pub fn canonical_json_fingerprint(value: &Value) -> String {
    let mut hasher = Sha256::new();
    hash_canonical_value(value, &mut hasher);
    format!("{:x}", hasher.finalize())
}

fn hash_canonical_value(val: &Value, hasher: &mut Sha256) {
    match val {
        Value::Null => hasher.update(b"null"),
        Value::Bool(true) => hasher.update(b"true"),
        Value::Bool(false) => hasher.update(b"false"),
        Value::Number(n) => {
            hasher.update(b"num:");
            hasher.update(n.to_string().as_bytes());
        }
        Value::String(s) => {
            hasher.update(b"str:");
            hasher.update((s.len() as u64).to_be_bytes());
            hasher.update(s.as_bytes());
        }
        Value::Array(arr) => {
            hasher.update(b"arr:[");
            for item in arr {
                hash_canonical_value(item, hasher);
                hasher.update(b",");
            }
            hasher.update(b"]");
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort_unstable();
            hasher.update(b"obj:{");
            for k in keys {
                hasher.update((k.len() as u64).to_be_bytes());
                hasher.update(k.as_bytes());
                hasher.update(b":");
                hash_canonical_value(&map[k], hasher);
                hasher.update(b";");
            }
            hasher.update(b"}");
        }
    }
}

/// Outcome of [`IdempotencyLedger::acquire`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdempotencyClaim<T> {
    /// Caller won the execution lease (`lease_token`) and should perform the side effect,
    /// then commit via [`IdempotencyLedger::complete`] or release via [`IdempotencyLedger::abandon`].
    Acquired {
        lease_token: u64,
        fingerprint: String,
    },
    /// Operation already succeeded earlier with the matching payload fingerprint.
    CachedReceipt(T),
    /// Another worker currently holds an active execution lease for this key + fingerprint.
    InFlight {
        remaining_lease_ms: u64,
    },
    /// Safety violation: `key` was already used with a DIFFERENT payload fingerprint!
    FingerprintConflict {
        expected_fingerprint: String,
        actual_fingerprint: String,
    },
}

#[derive(Debug, Clone)]
enum EntryStatus<T> {
    InFlight {
        lease_token: u64,
        expires_mono_ms: u64,
    },
    Completed {
        value: T,
        expires_mono_ms: u64,
    },
}

#[derive(Debug, Clone)]
struct LedgerEntry<T> {
    fingerprint: String,
    status: EntryStatus<T>,
    touched_mono_ms: u64,
}

#[derive(Debug)]
struct LedgerInner<T> {
    next_token: u64,
    entries: HashMap<String, LedgerEntry<T>>,
    hits: u64,
    conflicts: u64,
    acquisitions: u64,
    stale_takeovers: u64,
}

/// Telemetry snapshot of an [`IdempotencyLedger`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct IdempotencySnapshot {
    pub active_entries: usize,
    pub in_flight_entries: usize,
    pub completed_entries: usize,
    pub cache_hits: u64,
    pub fingerprint_conflicts: u64,
    pub acquisitions: u64,
    pub stale_takeovers: u64,
}

/// Thread-safe content-addressed idempotency ledger parameterizable over receipt type `T`.
#[derive(Clone, Debug)]
pub struct IdempotencyLedger<T: Clone> {
    cfg: IdempotencyConfig,
    clock: Arc<dyn ReliabilityClock>,
    inner: Arc<Mutex<LedgerInner<T>>>,
}

impl<T: Clone> Default for IdempotencyLedger<T> {
    fn default() -> Self {
        Self::new(IdempotencyConfig::default())
    }
}

impl<T: Clone> IdempotencyLedger<T> {
    pub fn new(cfg: IdempotencyConfig) -> Self {
        Self::with_clock(cfg, default_clock())
    }

    pub fn with_clock(cfg: IdempotencyConfig, clock: Arc<dyn ReliabilityClock>) -> Self {
        let sanitized = IdempotencyConfig {
            in_flight_lease: cfg.in_flight_lease.max(Duration::from_millis(50)),
            completed_ttl: cfg.completed_ttl.max(Duration::from_secs(1)),
            max_entries: cfg.max_entries.max(16),
        };
        Self {
            cfg: sanitized,
            clock,
            inner: Arc::new(Mutex::new(LedgerInner {
                next_token: 1,
                entries: HashMap::new(),
                hits: 0,
                conflicts: 0,
                acquisitions: 0,
                stale_takeovers: 0,
            })),
        }
    }

    /// Claims or deduplicates `key` against `payload`.
    pub fn acquire(&self, key: &str, payload: &Value) -> IdempotencyClaim<T> {
        let fp = canonical_json_fingerprint(payload);
        self.acquire_with_fingerprint(key, fp)
    }

    /// Claims or deduplicates `key` using a precomputed SHA-256 `fingerprint`.
    pub fn acquire_with_fingerprint(&self, key: &str, fingerprint: String) -> IdempotencyClaim<T> {
        let now_ms = self.clock.monotonic_ms();
        let lease_ms = u64::try_from(self.cfg.in_flight_lease.as_millis()).unwrap_or(60_000);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        if let Some(existing) = g.entries.get_mut(key) {
            let expired = match &existing.status {
                EntryStatus::Completed { expires_mono_ms, .. } => now_ms >= *expires_mono_ms,
                EntryStatus::InFlight { .. } => false,
            };
            if !expired {
                if existing.fingerprint != fingerprint {
                    let expected = existing.fingerprint.clone();
                    g.conflicts += 1;
                    return IdempotencyClaim::FingerprintConflict {
                        expected_fingerprint: expected,
                        actual_fingerprint: fingerprint,
                    };
                }
                match &existing.status {
                    EntryStatus::Completed { value, .. } => {
                        existing.touched_mono_ms = now_ms;
                        let cloned = value.clone();
                        g.hits += 1;
                        return IdempotencyClaim::CachedReceipt(cloned);
                    }
                    EntryStatus::InFlight { expires_mono_ms, .. } if now_ms < *expires_mono_ms => {
                        return IdempotencyClaim::InFlight {
                            remaining_lease_ms: expires_mono_ms - now_ms,
                        };
                    }
                    EntryStatus::InFlight { .. } => {
                        // Previous holder's lease expired: take over cleanly with a new fence token!
                        g.stale_takeovers += 1;
                    }
                }
            }
        }

        if g.entries.len() >= self.cfg.max_entries && !g.entries.contains_key(key) {
            Self::evict_locked(&mut g.entries, now_ms, self.cfg.max_entries);
        }

        let lease_token = g.next_token;
        g.next_token = g.next_token.saturating_add(1);
        g.acquisitions += 1;
        g.entries.insert(
            key.to_owned(),
            LedgerEntry {
                fingerprint: fingerprint.clone(),
                status: EntryStatus::InFlight {
                    lease_token,
                    expires_mono_ms: now_ms.saturating_add(lease_ms),
                },
                touched_mono_ms: now_ms,
            },
        );
        IdempotencyClaim::Acquired {
            lease_token,
            fingerprint,
        }
    }

    /// Extends an active in-flight lease if `lease_token` still matches the current fence token.
    pub fn renew_lease(&self, key: &str, lease_token: u64) -> bool {
        let now_ms = self.clock.monotonic_ms();
        let lease_ms = u64::try_from(self.cfg.in_flight_lease.as_millis()).unwrap_or(60_000);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = g.entries.get_mut(key)
            && let EntryStatus::InFlight {
                lease_token: cur_tok,
                expires_mono_ms,
            } = &mut entry.status
            && *cur_tok == lease_token
        {
            *expires_mono_ms = now_ms.saturating_add(lease_ms);
            entry.touched_mono_ms = now_ms;
            return true;
        }
        false
    }

    /// Commits a successful receipt `value` for `key` if `lease_token` matches (fencing out late
    /// zombies after lease expiry).
    pub fn complete(&self, key: &str, lease_token: u64, value: T) -> bool {
        let now_ms = self.clock.monotonic_ms();
        let ttl_ms = u64::try_from(self.cfg.completed_ttl.as_millis()).unwrap_or(3_600_000);
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = g.entries.get_mut(key)
            && matches!(
                entry.status,
                EntryStatus::InFlight {
                    lease_token: cur_tok,
                    ..
                } if cur_tok == lease_token
            )
        {
            entry.status = EntryStatus::Completed {
                value,
                expires_mono_ms: now_ms.saturating_add(ttl_ms),
            };
            entry.touched_mono_ms = now_ms;
            return true;
        }
        false
    }

    /// Releases an in-flight lease on transient failure so a subsequent retry can re-acquire `key`.
    pub fn abandon(&self, key: &str, lease_token: u64) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.entries.get(key).is_some_and(|e| {
            matches!(
                e.status,
                EntryStatus::InFlight {
                    lease_token: cur,
                    ..
                } if cur == lease_token
            )
        }) {
            g.entries.remove(key);
            return true;
        }
        false
    }

    pub fn snapshot(&self) -> IdempotencySnapshot {
        let now_ms = self.clock.monotonic_ms();
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let mut in_flight = 0usize;
        let mut completed = 0usize;
        for entry in g.entries.values() {
            match entry.status {
                EntryStatus::InFlight { expires_mono_ms, .. } if now_ms < expires_mono_ms => {
                    in_flight += 1;
                }
                EntryStatus::Completed { expires_mono_ms, .. } if now_ms < expires_mono_ms => {
                    completed += 1;
                }
                _ => {}
            }
        }
        IdempotencySnapshot {
            active_entries: in_flight + completed,
            in_flight_entries: in_flight,
            completed_entries: completed,
            cache_hits: g.hits,
            fingerprint_conflicts: g.conflicts,
            acquisitions: g.acquisitions,
            stale_takeovers: g.stale_takeovers,
        }
    }

    fn evict_locked(
        map: &mut HashMap<String, LedgerEntry<T>>,
        now_ms: u64,
        max_entries: usize,
    ) {
        map.retain(|_, e| match e.status {
            EntryStatus::InFlight { expires_mono_ms, .. } => now_ms < expires_mono_ms,
            EntryStatus::Completed { expires_mono_ms, .. } => now_ms < expires_mono_ms,
        });
        if map.len() >= max_entries
            && let Some(oldest_completed) = map
                .iter()
                .filter(|(_, e)| matches!(e.status, EntryStatus::Completed { .. }))
                .min_by_key(|(_, e)| e.touched_mono_ms)
                .map(|(k, _)| k.clone())
        {
            map.remove(&oldest_completed);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::reliability::ManualClock;
    use serde_json::json;

    #[test]
    fn deduplicates_canonical_json_detects_payload_mismatch_and_fences_expired_leases() {
        let clock = Arc::new(ManualClock::new(1_766_660_000_000));
        let ledger = IdempotencyLedger::<String>::with_clock(
            IdempotencyConfig {
                in_flight_lease: Duration::from_secs(10),
                completed_ttl: Duration::from_secs(60),
                max_entries: 64,
            },
            clock.clone(),
        );

        // Key order in JSON objects must NOT change canonical fingerprint!
        let p1 = json!({"b": [1, 2], "a": {"x": true, "y": "ok"}});
        let p2 = json!({"a": {"y": "ok", "x": true}, "b": [1, 2]});
        assert_eq!(canonical_json_fingerprint(&p1), canonical_json_fingerprint(&p2));

        let tok1 = match ledger.acquire("op-1", &p1) {
            IdempotencyClaim::Acquired { lease_token, .. } => lease_token,
            other => panic!("expected Acquired, got {other:?}"),
        };
        assert!(matches!(
            ledger.acquire("op-1", &p2),
            IdempotencyClaim::InFlight { .. }
        ));

        // Reusing `"op-1"` with mutated arguments must trigger FingerprintConflict!
        assert!(matches!(
            ledger.acquire("op-1", &json!({"b": [1, 3], "a": {"x": true, "y": "ok"}})),
            IdempotencyClaim::FingerprintConflict { .. }
        ));

        // Simulate worker 1 stall beyond 10s lease -> worker 2 takes over, fencing out worker 1!
        clock.advance(Duration::from_secs(12));
        let tok2 = match ledger.acquire("op-1", &p2) {
            IdempotencyClaim::Acquired { lease_token, .. } => lease_token,
            other => panic!("expected takeover Acquired, got {other:?}"),
        };
        assert_ne!(tok1, tok2);
        assert!(!ledger.complete("op-1", tok1, "stale-worker-1".into()));
        assert!(ledger.complete("op-1", tok2, "committed-v2".into()));

        assert_eq!(
            ledger.acquire("op-1", &p1),
            IdempotencyClaim::CachedReceipt("committed-v2".into())
        );
        assert_eq!(ledger.snapshot().stale_takeovers, 1);
    }
}
