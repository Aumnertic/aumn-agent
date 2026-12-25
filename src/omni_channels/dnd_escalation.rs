use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::card_ast::{CardAccentColor, KeyValueItem, UniversalCard};
use super::envelope::{OutboundAction, OutboundTarget};
use super::error::OmniResult;
use super::presence_tracker::PresenceTracker;
use super::sqlite_schema::OmniPersistenceStore;

const DIGEST_NAMESPACE: &str = "omni_deferred_digests";

/// Urgency tier governing quiet-hours suppression, silent delivery, and multi-channel escalation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationUrgency {
    /// Batch into next post-quiet-hours digest card.
    LowDigest,
    /// Deliver immediately during active hours; defer to digest during quiet hours / DND.
    Normal,
    /// Deliver silently to primary channel even during quiet hours; escalate if unacknowledged.
    HighPriority,
    /// Bypass DND & quiet hours immediately with audible alert and rapid multi-channel escalation.
    CriticalBreakGlass,
}

/// Timezone-aware Quiet-Hours & manual Do-Not-Disturb policy for an `OmniPrincipal`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuietHoursPolicy {
    pub enabled: bool,
    pub timezone_iana: String,
    /// Start minute from midnight (`0..1440`), e.g. `22 * 60 = 1320` (22:00).
    pub start_minute_local: u16,
    /// End minute from midnight (`0..1440`), e.g. `7 * 60 + 30 = 450` (07:30).
    pub end_minute_local: u16,
    /// Bitmask of active weekdays (Bit 0 = Monday .. Bit 6 = Sunday; `0b111_1111` = every day).
    pub active_weekdays_mask: u8,
    /// Optional manual DND snooze expiration timestamp (ms UTC).
    pub manual_dnd_until_ms: Option<i64>,
}

impl Default for QuietHoursPolicy {
    fn default() -> Self {
        Self {
            enabled: true,
            timezone_iana: "UTC".into(),
            start_minute_local: 22 * 60,
            end_minute_local: 7 * 60 + 30,
            active_weekdays_mask: 0b111_1111,
            manual_dnd_until_ms: None,
        }
    }
}

impl QuietHoursPolicy {
    /// Evaluate whether `now_ms` falls within manual DND or scheduled local quiet hours.
    pub fn is_quiet_at(&self, now_ms: i64) -> bool {
        if let Some(until) = self.manual_dnd_until_ms
            && now_ms < until
        {
            return true;
        }
        if !self.enabled {
            return false;
        }

        let tz = TimeZone::get(&self.timezone_iana).unwrap_or(TimeZone::UTC);
        let Ok(ts) = Timestamp::from_millisecond(now_ms) else {
            return false;
        };
        let zoned = ts.to_zoned(tz);
        let weekday_bit = match zoned.weekday() {
            jiff::civil::Weekday::Monday => 0,
            jiff::civil::Weekday::Tuesday => 1,
            jiff::civil::Weekday::Wednesday => 2,
            jiff::civil::Weekday::Thursday => 3,
            jiff::civil::Weekday::Friday => 4,
            jiff::civil::Weekday::Saturday => 5,
            jiff::civil::Weekday::Sunday => 6,
        };
        if (self.active_weekdays_mask & (1 << weekday_bit)) == 0 {
            return false;
        }

        let minute_of_day = (zoned.hour() as u16) * 60 + (zoned.minute() as u16);
        let start = self.start_minute_local.min(1439);
        let end = self.end_minute_local.min(1439);

        if start == end {
            false
        } else if start < end {
            // Same-day window (e.g. 13:00 -> 14:00)
            minute_of_day >= start && minute_of_day < end
        } else {
            // Overnight window crossing midnight (e.g. 22:00 -> 07:30)
            minute_of_day >= start || minute_of_day < end
        }
    }
}

/// Deferred notification item held during quiet hours for post-DND digest synthesis.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredDigestEntry {
    pub entry_id: String,
    pub principal_id: String,
    pub title: String,
    pub summary: String,
    pub urgency: NotificationUrgency,
    pub queued_at_ms: i64,
}

/// Multi-step unacknowledged alert escalation ladder state.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveEscalationJob {
    pub escalation_id: String,
    pub principal_id: String,
    pub title: String,
    pub body: String,
    pub urgency: NotificationUrgency,
    pub candidate_targets: Vec<OutboundTarget>,
    pub current_rung: usize,
    pub step_timeout_ms: u64,
    pub next_escalation_at_ms: i64,
    pub acknowledged: bool,
}

/// Routing decision computed by `DndEscalationRouter::plan_notification`.
#[derive(Debug, Clone, PartialEq)]
pub enum NotificationRouteDecision {
    /// Queued silently for post-quiet-hours summary digest.
    DeferredToDigest { entry_id: String, queued_count: usize },
    /// Dispatch immediately to selected target(s), optionally tracking an escalation ladder.
    DispatchNow {
        actions: Vec<OutboundAction>,
        escalation_id: Option<String>,
    },
}

/// Urgency-aware DND, Quiet-Hours Digest Coalescer & Multi-Channel Escalation Router.
pub struct DndEscalationRouter {
    store: Arc<OmniPersistenceStore>,
    presence: Arc<PresenceTracker>,
    policies: Mutex<HashMap<String, QuietHoursPolicy>>,
    escalations: Mutex<HashMap<String, ActiveEscalationJob>>,
    default_escalation_step_ms: u64,
}

impl DndEscalationRouter {
    pub fn new(
        store: Arc<OmniPersistenceStore>,
        presence: Arc<PresenceTracker>,
        default_escalation_step_ms: u64,
    ) -> Self {
        Self {
            store,
            presence,
            policies: Mutex::new(HashMap::new()),
            escalations: Mutex::new(HashMap::new()),
            default_escalation_step_ms: default_escalation_step_ms.max(15_000),
        }
    }

    pub fn set_policy(&self, principal_id: impl Into<String>, policy: QuietHoursPolicy) {
        self.policies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(principal_id.into(), policy);
    }

    pub fn policy_for(&self, principal_id: &str) -> QuietHoursPolicy {
        self.policies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(principal_id)
            .cloned()
            .unwrap_or_default()
    }

    /// Route an outbound notification for `principal_id` according to local quiet hours, urgency,
    /// and ranked cross-channel presence.
    pub fn plan_notification(
        &self,
        principal_id: &str,
        title: &str,
        body: &str,
        urgency: NotificationUrgency,
        track_escalation: bool,
        now_ms: i64,
    ) -> OmniResult<NotificationRouteDecision> {
        let policy = self.policy_for(principal_id);
        let in_quiet_hours = policy.is_quiet_at(now_ms);

        // Defer LowDigest always, and defer Normal during quiet hours / DND.
        if urgency == NotificationUrgency::LowDigest
            || (in_quiet_hours && urgency == NotificationUrgency::Normal)
        {
            let entry = DeferredDigestEntry {
                entry_id: format!("dig_{}", Uuid::new_v4().simple()),
                principal_id: principal_id.to_string(),
                title: title.to_string(),
                summary: body.to_string(),
                urgency,
                queued_at_ms: now_ms,
            };
            let mut list: Vec<DeferredDigestEntry> = self
                .store
                .get_json_doc(DIGEST_NAMESPACE, principal_id)?
                .unwrap_or_default();
            let entry_id = entry.entry_id.clone();
            list.push(entry);
            let queued_count = list.len();
            self.store
                .put_json_doc(DIGEST_NAMESPACE, principal_id, &list, now_ms)?;
            return Ok(NotificationRouteDecision::DeferredToDigest {
                entry_id,
                queued_count,
            });
        }

        let ranked = self
            .presence
            .rank_delivery_targets(principal_id, true, now_ms)?;
        if ranked.is_empty() {
            return Ok(NotificationRouteDecision::DispatchNow {
                actions: Vec::new(),
                escalation_id: None,
            });
        }

        let candidate_targets: Vec<OutboundTarget> =
            ranked.into_iter().map(|r| r.target).collect();

        let silent = in_quiet_hours && urgency == NotificationUrgency::HighPriority;
        let formatted_text = format!("**{title}**\n{body}");

        // CriticalBreakGlass fans out to top 2 distinct channels immediately if available;
        // HighPriority & Normal start at the highest-ranked active channel (Rung 0).
        let initial_fanout = if urgency == NotificationUrgency::CriticalBreakGlass {
            candidate_targets.len().min(2)
        } else {
            1
        };

        let actions: Vec<OutboundAction> = candidate_targets
            .iter()
            .take(initial_fanout)
            .map(|target| OutboundAction::SendText {
                target: target.clone(),
                text: formatted_text.clone(),
                disable_link_preview: false,
                silent_notification: silent,
            })
            .collect();

        let escalation_id = if track_escalation
            && urgency >= NotificationUrgency::HighPriority
            && candidate_targets.len() > initial_fanout
        {
            let esc_id = format!("esc_{}", Uuid::new_v4().simple());
            let step_ms = if urgency == NotificationUrgency::CriticalBreakGlass {
                self.default_escalation_step_ms / 2
            } else {
                self.default_escalation_step_ms
            };
            let job = ActiveEscalationJob {
                escalation_id: esc_id.clone(),
                principal_id: principal_id.to_string(),
                title: title.to_string(),
                body: body.to_string(),
                urgency,
                candidate_targets,
                current_rung: initial_fanout - 1,
                step_timeout_ms: step_ms.max(5_000),
                next_escalation_at_ms: now_ms.saturating_add(step_ms.max(5_000) as i64),
                acknowledged: false,
            };
            self.escalations
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(esc_id.clone(), job);
            Some(esc_id)
        } else {
            None
        };

        Ok(NotificationRouteDecision::DispatchNow {
            actions,
            escalation_id,
        })
    }

    /// Mark an active escalation ladder acknowledged (e.g. user replied or clicked a card button).
    pub fn acknowledge_escalation(&self, escalation_id: &str) -> bool {
        let mut guard = self.escalations.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(job) = guard.get_mut(escalation_id) {
            job.acknowledged = true;
            guard.remove(escalation_id);
            true
        } else {
            false
        }
    }

    /// Advance due unacknowledged escalations to their next fallback channel rung at `now_ms`.
    pub fn poll_due_escalations(&self, now_ms: i64) -> Vec<OutboundAction> {
        let mut guard = self.escalations.lock().unwrap_or_else(|e| e.into_inner());
        let mut out = Vec::new();
        let mut completed_ids = Vec::new();

        for (esc_id, job) in guard.iter_mut() {
            if job.acknowledged {
                completed_ids.push(esc_id.clone());
                continue;
            }
            if now_ms >= job.next_escalation_at_ms {
                let next_rung = job.current_rung + 1;
                if let Some(next_target) = job.candidate_targets.get(next_rung).cloned() {
                    job.current_rung = next_rung;
                    job.next_escalation_at_ms = now_ms.saturating_add(job.step_timeout_ms as i64);
                    out.push(OutboundAction::SendText {
                        target: next_target,
                        text: format!(
                            "🚨 **[Escalated Rung #{}] {}**\n{}",
                            next_rung + 1,
                            job.title,
                            job.body
                        ),
                        disable_link_preview: false,
                        silent_notification: false,
                    });
                } else {
                    completed_ids.push(esc_id.clone());
                }
            }
        }
        for id in completed_ids {
            guard.remove(&id);
        }
        out
    }

    /// Flush deferred quiet-hours notifications for `principal_id` into a single `UniversalCard` digest
    /// once quiet hours have ended (or when `force_flush` is requested).
    pub fn flush_digest_if_awake(
        &self,
        principal_id: &str,
        force_flush: bool,
        now_ms: i64,
    ) -> OmniResult<Option<OutboundAction>> {
        if !force_flush && self.policy_for(principal_id).is_quiet_at(now_ms) {
            return Ok(None);
        }
        let entries: Vec<DeferredDigestEntry> = self
            .store
            .get_json_doc(DIGEST_NAMESPACE, principal_id)?
            .unwrap_or_default();
        if entries.is_empty() {
            return Ok(None);
        }

        let ranked = self
            .presence
            .rank_delivery_targets(principal_id, true, now_ms)?;
        let Some(best) = ranked.first() else {
            return Ok(None);
        };

        self.store.delete_json_doc(DIGEST_NAMESPACE, principal_id)?;

        let bullets = entries
            .iter()
            .enumerate()
            .map(|(i, e)| format!("{}. **{}** — {}", i + 1, e.title, e.summary))
            .collect::<Vec<_>>()
            .join("\n");

        let card = UniversalCard::builder(format!("digest:{principal_id}:{now_ms}"))
            .header_with_badge(
                format!("Quiet-Hours Digest ({} updates)", entries.len()),
                Some("Summary of notifications held during Do-Not-Disturb".into()),
                CardAccentColor::InfoBlue,
                "DIGEST",
                CardAccentColor::InfoBlue,
            )
            .key_values(
                vec![KeyValueItem::new("Deferred Items", entries.len().to_string())],
                true,
            )
            .markdown(bullets)
            .build();

        Ok(Some(OutboundAction::SendCard {
            target: best.target.clone(),
            card,
        }))
    }
}
