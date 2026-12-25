use std::collections::{BTreeMap, HashMap};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use super::PlatformCapabilities;
use super::envelope::{InboundEvent, OutboundTarget};
use super::error::{OmniResult, PlatformId};
use super::identity_graph::IdentityGraphStore;
use super::thread_context::ThreadContextIr;

/// Explicit or inferred availability status of a principal on a specific platform.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PresenceState {
    ActiveOnline,
    MobileReachable,
    IdleAway,
    DoNotDisturb,
    Offline,
}

impl PresenceState {
    pub fn availability_multiplier(self) -> f64 {
        match self {
            Self::ActiveOnline => 1.0,
            Self::MobileReachable => 0.9,
            Self::IdleAway => 0.55,
            Self::DoNotDisturb => 0.1,
            Self::Offline => 0.25,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChannelPresenceRecord {
    pub principal_id: String,
    pub platform: PlatformId,
    pub last_active_ms: i64,
    pub last_container_id: String,
    pub last_thread: ThreadContextIr,
    pub state: PresenceState,
    pub interaction_count: u64,
}

/// Scored candidate destination returned by `PresenceTracker::rank_delivery_targets`.
#[derive(Debug, Clone, PartialEq)]
pub struct RankedDeliveryTarget {
    pub target: OutboundTarget,
    pub score: f64,
    pub state: PresenceState,
    pub supports_native_cards: bool,
}

/// Tracks live user activity across all paired IM platforms and ranks the optimal outbound channel
/// for proactive notifications, session handoffs, and interactive tool-approval cards.
pub struct PresenceTracker {
    identity_graph: Arc<IdentityGraphStore>,
    recency_half_life_ms: f64,
    platform_weights: Mutex<BTreeMap<(String, PlatformId), f64>>,
    records: Mutex<HashMap<(String, PlatformId), ChannelPresenceRecord>>,
}

impl PresenceTracker {
    pub fn new(identity_graph: Arc<IdentityGraphStore>, recency_half_life_ms: u64) -> Self {
        Self {
            identity_graph,
            recency_half_life_ms: (recency_half_life_ms.max(60_000)) as f64,
            platform_weights: Mutex::new(BTreeMap::new()),
            records: Mutex::new(HashMap::new()),
        }
    }

    /// Update live presence affinity whenever an authenticated `InboundEvent` arrives from `principal_id`.
    pub fn observe_inbound(&self, principal_id: &str, event: &InboundEvent) {
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let key = (principal_id.to_string(), event.platform);
        let prev_count = guard.get(&key).map_or(0, |r| r.interaction_count);
        let preserved_state = guard
            .get(&key)
            .map(|r| r.state)
            .filter(|&s| s == PresenceState::DoNotDisturb)
            .unwrap_or_else(|| default_active_state_for_platform(event.platform));

        guard.insert(
            key,
            ChannelPresenceRecord {
                principal_id: principal_id.to_string(),
                platform: event.platform,
                last_active_ms: event.timestamp_ms,
                last_container_id: event.scope.container_id.clone(),
                last_thread: event
                    .thread
                    .for_outbound_reply(event.platform_message_id.as_deref()),
                state: preserved_state,
                interaction_count: prev_count.saturating_add(1),
            },
        );
    }

    /// Explicitly set presence state (e.g. from `/status dnd` or external calendar busy sync).
    pub fn set_explicit_presence(
        &self,
        principal_id: &str,
        platform: PlatformId,
        container_id: impl Into<String>,
        state: PresenceState,
        now_ms: i64,
    ) {
        let mut guard = self.records.lock().unwrap_or_else(|e| e.into_inner());
        let key = (principal_id.to_string(), platform);
        if let Some(existing) = guard.get_mut(&key) {
            existing.state = state;
            existing.last_active_ms = now_ms;
        } else {
            guard.insert(
                key,
                ChannelPresenceRecord {
                    principal_id: principal_id.to_string(),
                    platform,
                    last_active_ms: now_ms,
                    last_container_id: container_id.into(),
                    last_thread: ThreadContextIr::unthreaded(),
                    state,
                    interaction_count: 0,
                },
            );
        }
    }

    /// Configure a user-specified preference multiplier (`0.1 ..= 3.0`) for a platform.
    pub fn set_platform_preference(&self, principal_id: &str, platform: PlatformId, weight: f64) {
        let clamped = if weight.is_finite() { weight.clamp(0.1, 3.0) } else { 1.0 };
        self.platform_weights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert((principal_id.to_string(), platform), clamped);
    }

    pub fn latest_presence(
        &self,
        principal_id: &str,
        platform: PlatformId,
    ) -> Option<ChannelPresenceRecord> {
        self.records
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(&(principal_id.to_string(), platform))
            .cloned()
    }

    /// Rank all reachable outbound targets for `principal_id` at `now_ms`.
    ///
    /// Combines exponential recency decay `2^(-elapsed / half_life)`, explicit presence state,
    /// user preference weights, and an interactive-card capability bonus when `prefer_interactive_card` is set.
    pub fn rank_delivery_targets(
        &self,
        principal_id: &str,
        prefer_interactive_card: bool,
        now_ms: i64,
    ) -> OmniResult<Vec<RankedDeliveryTarget>> {
        let bindings = self.identity_graph.list_bindings_for_principal(principal_id)?;
        let records_snap = self.records.lock().unwrap_or_else(|e| e.into_inner()).clone();
        let weights_snap = self
            .platform_weights
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();

        let mut candidates: HashMap<PlatformId, RankedDeliveryTarget> = HashMap::new();

        for binding in bindings {
            let key = (principal_id.to_string(), binding.platform);
            let rec_opt = records_snap.get(&key);

            let Some(container_id) = rec_opt
                .map(|r| r.last_container_id.clone())
                .or(binding.dm_container_id)
                .filter(|c| !c.trim().is_empty())
            else {
                continue;
            };

            let caps = PlatformCapabilities::defaults_for(binding.platform);
            let (recency_factor, state, thread) = match rec_opt {
                Some(rec) => {
                    let elapsed_ms = (now_ms.saturating_sub(rec.last_active_ms)).max(0) as f64;
                    let decay = (-std::f64::consts::LN_2 * elapsed_ms / self.recency_half_life_ms).exp();
                    // Floor decay at 0.15 so older verified channels remain reachable fallbacks.
                    let inferred = if rec.state == PresenceState::ActiveOnline && elapsed_ms > 1_800_000.0 {
                        PresenceState::IdleAway
                    } else {
                        rec.state
                    };
                    (decay.max(0.15), inferred, rec.last_thread.clone())
                }
                None => (0.20, PresenceState::Offline, ThreadContextIr::unthreaded()),
            };

            let user_weight = weights_snap.get(&key).copied().unwrap_or(1.0);
            let card_bonus = if prefer_interactive_card && caps.supports_native_cards {
                1.25
            } else {
                1.0
            };
            let score = recency_factor * state.availability_multiplier() * user_weight * card_bonus;

            let target = OutboundTarget {
                platform: binding.platform,
                container_id,
                workspace_id: (binding.tenant_id != "_").then_some(binding.tenant_id),
                thread,
                ephemeral_user_id: None,
                interaction_token: None,
                response_url: None,
            };

            candidates.insert(
                binding.platform,
                RankedDeliveryTarget {
                    target,
                    score,
                    state,
                    supports_native_cards: caps.supports_native_cards,
                },
            );
        }

        let mut ranked: Vec<RankedDeliveryTarget> = candidates.into_values().collect();
        ranked.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.target.platform.cmp(&b.target.platform))
        });
        Ok(ranked)
    }
}

fn default_active_state_for_platform(platform: PlatformId) -> PresenceState {
    match platform {
        PlatformId::Telegram | PlatformId::WeCom | PlatformId::DingTalk => {
            PresenceState::MobileReachable
        }
        _ => PresenceState::ActiveOnline,
    }
}
