use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Rate-limit scope reported by Discord's `X-RateLimit-Scope` header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscordLimitScope {
    User,
    Global,
    Shared,
}

impl DiscordLimitScope {
    pub fn from_header(val: &str) -> Self {
        match val.trim().to_ascii_lowercase().as_str() {
            "global" => Self::Global,
            "shared" => Self::Shared,
            _ => Self::User,
        }
    }
}

/// Snapshot of a single Discord `X-RateLimit-Bucket` state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscordBucketState {
    pub bucket_id: String,
    pub limit: u32,
    pub remaining: u32,
    pub reset_at_ms: i64,
    pub scope: DiscordLimitScope,
}

/// Reservation returned before executing a Discord REST request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscordRoutePermit {
    pub route_key: String,
    pub bucket_id: String,
    pub wait_ms: u64,
}

#[derive(Default)]
struct SchedulerInner {
    route_to_bucket: HashMap<String, String>,
    buckets: HashMap<String, DiscordBucketState>,
    global_reset_at_ms: i64,
}

/// Discord REST API v10 Per-Route `X-RateLimit` Bucket Scheduler.
///
/// Tracks dynamic `X-RateLimit-Bucket` hashes per normalized major-parameter route
/// (`channels/{id}`, `guilds/{id}`, `webhooks/{id}`), enforces `X-RateLimit-Remaining == 0`
/// pre-flight waits using `X-RateLimit-Reset-After`, and coordinates global 429 locks.
#[derive(Default)]
pub struct DiscordRateLimitScheduler {
    inner: Mutex<SchedulerInner>,
}

impl DiscordRateLimitScheduler {
    pub fn new() -> Self {
        Self::default()
    }

    /// Normalize a Discord REST `(HTTP method, path)` into a canonical rate-limit route key.
    ///
    /// Per Discord API v10 rules:
    /// - Major parameters (`channels/{id}`, `guilds/{id}`, `webhooks/{id}/{token}`) remain literal.
    /// - All other numeric Snowflake / dynamic IDs (`messages/{id}`, `members/{id}`, `reactions/{emoji}`)
    ///   collapse to `:id` / `:param` so requests share the same route key.
    /// - `DELETE /channels/{id}/messages/:id` has an independent bucket from `GET`/`PATCH`.
    pub fn normalize_route(method: &str, raw_path: &str) -> String {
        let clean_path = raw_path.split('?').next().unwrap_or(raw_path).trim_matches('/');
        let clean_path = clean_path
            .strip_prefix("api/v10/")
            .or_else(|| clean_path.strip_prefix("api/"))
            .unwrap_or(clean_path);

        let segments: Vec<&str> = clean_path.split('/').filter(|s| !s.is_empty()).collect();
        let mut out_segments: Vec<String> = Vec::with_capacity(segments.len());
        let mut idx = 0;

        while idx < segments.len() {
            let seg = segments[idx];
            match seg {
                "channels" | "guilds" => {
                    out_segments.push(seg.to_string());
                    if idx + 1 < segments.len() {
                        out_segments.push(segments[idx + 1].to_string());
                        idx += 2;
                        continue;
                    }
                }
                "webhooks" => {
                    out_segments.push("webhooks".to_string());
                    if idx + 1 < segments.len() {
                        out_segments.push(segments[idx + 1].to_string());
                    }
                    if idx + 2 < segments.len() && !is_discord_keyword(segments[idx + 2]) {
                        out_segments.push(":webhook_token".to_string());
                        idx += 3;
                        continue;
                    }
                    idx += 2;
                    continue;
                }
                "reactions" => {
                    out_segments.push("reactions".to_string());
                    if idx + 1 < segments.len() {
                        out_segments.push(":emoji".to_string());
                        idx += 2;
                        continue;
                    }
                }
                "interactions" => {
                    out_segments.push("interactions".to_string());
                    if idx + 2 < segments.len() {
                        out_segments.push(":interaction_id".to_string());
                        out_segments.push(":interaction_token".to_string());
                        idx += 3;
                        continue;
                    }
                }
                _ => {
                    if is_snowflake_or_dynamic_id(seg) {
                        out_segments.push(":id".to_string());
                    } else {
                        out_segments.push(seg.to_string());
                    }
                }
            }
            idx += 1;
        }

        format!("{} /{}", method.trim().to_ascii_uppercase(), out_segments.join("/"))
    }

    /// Reserve a permit for `(method, path)` at `now_ms`, returning required pre-flight sleep `wait_ms`.
    pub fn acquire_permit(&self, method: &str, path: &str, now_ms: i64) -> DiscordRoutePermit {
        let route_key = Self::normalize_route(method, path);
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        let global_wait = if guard.global_reset_at_ms > now_ms {
            (guard.global_reset_at_ms - now_ms) as u64
        } else {
            0
        };

        let bucket_id = guard
            .route_to_bucket
            .get(&route_key)
            .cloned()
            .unwrap_or_else(|| format!("provisional:{route_key}"));

        let mut bucket_wait = 0u64;
        if let Some(bucket) = guard.buckets.get_mut(&bucket_id) {
            if now_ms >= bucket.reset_at_ms {
                bucket.remaining = bucket.limit.max(1);
            }
            if bucket.remaining > 0 {
                bucket.remaining -= 1;
            } else if bucket.reset_at_ms > now_ms {
                bucket_wait = (bucket.reset_at_ms - now_ms) as u64;
            }
        }

        DiscordRoutePermit {
            route_key,
            bucket_id,
            wait_ms: global_wait.max(bucket_wait),
        }
    }

    /// Ingest Discord `X-RateLimit-*` response headers (lowercased keys) and HTTP status after a call.
    pub fn observe_response_headers(
        &self,
        route_key: &str,
        status: u16,
        headers: &BTreeMap<String, String>,
        retry_after_body_ms: Option<u64>,
        now_ms: i64,
    ) -> Option<u64> {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());

        let is_global = headers
            .get("x-ratelimit-global")
            .is_some_and(|v| v.eq_ignore_ascii_case("true"));

        let reset_after_ms = headers
            .get("x-ratelimit-reset-after")
            .or_else(|| headers.get("retry-after"))
            .and_then(|s| parse_seconds_to_ms(s))
            .or(retry_after_body_ms);

        let absolute_reset_ms = reset_after_ms
            .map(|delta| now_ms.saturating_add(delta as i64))
            .or_else(|| {
                headers
                    .get("x-ratelimit-reset")
                    .and_then(|s| s.trim().parse::<f64>().ok())
                    .filter(|v| v.is_finite() && *v > 0.0)
                    .map(|epoch_s| (epoch_s * 1_000.0).ceil() as i64)
            });

        if is_global
            && let Some(until_ms) = absolute_reset_ms
        {
            guard.global_reset_at_ms = guard.global_reset_at_ms.max(until_ms);
        }

        let bucket_hash = headers
            .get("x-ratelimit-bucket")
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .or_else(|| guard.route_to_bucket.get(route_key).cloned())
            .unwrap_or_else(|| format!("provisional:{route_key}"));

        guard
            .route_to_bucket
            .insert(route_key.to_string(), bucket_hash.clone());

        let limit = headers
            .get("x-ratelimit-limit")
            .and_then(|s| s.trim().parse::<u32>().ok())
            .unwrap_or(5);
        let remaining = if status == 429 {
            0
        } else {
            headers
                .get("x-ratelimit-remaining")
                .and_then(|s| s.trim().parse::<u32>().ok())
                .unwrap_or(1)
        };
        let scope = headers
            .get("x-ratelimit-scope")
            .map(|s| DiscordLimitScope::from_header(s))
            .unwrap_or(DiscordLimitScope::User);

        if let Some(reset_at_ms) = absolute_reset_ms {
            let bucket_id = bucket_hash.clone();
            guard.buckets.insert(
                bucket_hash,
                DiscordBucketState {
                    bucket_id,
                    limit,
                    remaining,
                    reset_at_ms,
                    scope,
                },
            );
        }

        if status == 429 {
            Some(reset_after_ms.unwrap_or(1_000))
        } else {
            None
        }
    }

    pub fn bucket_snapshot(&self, route_key: &str) -> Option<DiscordBucketState> {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        let bid = guard.route_to_bucket.get(route_key)?;
        guard.buckets.get(bid).cloned()
    }

    pub fn global_reset_at_ms(&self) -> i64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .global_reset_at_ms
    }
}

fn parse_seconds_to_ms(raw: &str) -> Option<u64> {
    let val = raw.trim().parse::<f64>().ok()?;
    if !val.is_finite() || val < 0.0 {
        return None;
    }
    Some((val * 1_000.0).ceil() as u64)
}

fn is_snowflake_or_dynamic_id(segment: &str) -> bool {
    !segment.is_empty() && segment.bytes().all(|b| b.is_ascii_digit())
}

fn is_discord_keyword(segment: &str) -> bool {
    matches!(segment, "messages" | "slack" | "github")
}
