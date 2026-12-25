//! Smart Focus-Block & DND Notification Gate Synchronizer (`FocusDndSynchronizer`).
//!
//! Synchronizes `aumn-cal` deep-work / focus blocks, active high-stakes meetings, and local
//! quiet hours into `aumn-agent` notification gating AND temporary reversible conversation
//! policy leases (`"digest_only"`) in `aumn-hub`!

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use jiff::Timestamp;
use jiff::tz::TimeZone;
use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::cal_client::CalendarEvent;
use crate::inbox_client::{ConversationRecord, InboxEvent};
use crate::trilogy_federation::transport::{CausalTraceContext, TrilogyDualClient};

const DND_LEASE_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS trilogy_dnd_policy_leases (
    lease_key           TEXT PRIMARY KEY,
    hub_source          TEXT NOT NULL,
    hub_conversation_id TEXT NOT NULL,
    previous_policy     TEXT NOT NULL,
    leased_policy       TEXT NOT NULL,
    reason_event_id     TEXT NOT NULL,
    expires_at_ms       INTEGER NOT NULL,
    created_at_ms       INTEGER NOT NULL
);
";

/// Real-time notification gating mode derived from `aumn-cal` + operator overrides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationGateMode {
    /// Normal immediate notification delivery.
    Open,
    /// User is in a scheduled `category == "focus"` deep-work block: batch routine messages until block ends.
    FocusDeepWorkBatch,
    /// User is currently inside an active confirmed meeting: only VIP / BreakGlass / room-change alerts pierce.
    ActiveMeetingDnd,
    /// Local nighttime quiet hours: hold all non-BreakGlass pings until morning wakeup hour.
    QuietHoursSleep,
    /// Explicit manual operator DND override active until `expires_at_ms`.
    ManualDndOverride,
}

impl NotificationGateMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::FocusDeepWorkBatch => "focus_deep_work_batch",
            Self::ActiveMeetingDnd => "active_meeting_dnd",
            Self::QuietHoursSleep => "quiet_hours_sleep",
            Self::ManualDndOverride => "manual_dnd_override",
        }
    }

    pub const fn is_gated(self) -> bool {
        !matches!(self, Self::Open)
    }
}

/// Current active notification gate state snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActiveGateStatus {
    pub mode: NotificationGateMode,
    pub active_cal_event_id: Option<String>,
    pub active_cal_event_title: Option<String>,
    pub release_at_ms: Option<i64>,
    pub leased_hub_conversations: usize,
    pub rationale: String,
}

/// Admission decision for an outbound or inbound notification under the active DND gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "gate_action", rename_all = "snake_case")]
pub enum GateRoutingDecision {
    DeliverImmediately {
        reason: String,
    },
    PierceDndBreakGlass {
        pierce_reason: String,
    },
    HoldForDigestBatch {
        release_at_ms: i64,
        mode: NotificationGateMode,
    },
}

/// Policy configuration for [`FocusDndSynchronizer`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FocusDndConfig {
    pub timezone: String,
    pub enable_quiet_hours: bool,
    /// Quiet hours start minute-of-day (default: `23:00` = `1380`).
    pub quiet_start_min_of_day: i32,
    /// Quiet hours end minute-of-day (default: `07:30` = `450`).
    pub quiet_end_min_of_day: i32,
    /// When `true`, temporarily patches noisy `"normal"` group channels in `aumn-hub` to `"digest_only"`
    /// during active `aumn-cal` focus blocks, restoring `"normal"` automatically once focus ends!
    pub sync_hub_group_digest_leases: bool,
    pub vip_break_glass_senders: BTreeSet<String>,
}

impl Default for FocusDndConfig {
    fn default() -> Self {
        Self {
            timezone: "Asia/Shanghai".to_owned(),
            enable_quiet_hours: true,
            quiet_start_min_of_day: 23 * 60,
            quiet_end_min_of_day: 7 * 60 + 30,
            sync_hub_group_digest_leases: true,
            vip_break_glass_senders: BTreeSet::new(),
        }
    }
}

#[derive(Debug, Clone)]
struct ManualOverride {
    mode: NotificationGateMode,
    until_ms: i64,
    reason: String,
}

/// Synchronizes `aumn-cal` focus/meeting blocks with `aumn-agent` DND gating & `aumn-hub` policy leases.
#[derive(Clone)]
pub struct FocusDndSynchronizer {
    cfg: FocusDndConfig,
    client: TrilogyDualClient,
    conn: Arc<Mutex<Connection>>,
    manual_override: Arc<Mutex<Option<ManualOverride>>>,
    cached_status: Arc<Mutex<ActiveGateStatus>>,
}

impl FocusDndSynchronizer {
    pub fn new(cfg: FocusDndConfig, client: TrilogyDualClient) -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        Self::with_connection(cfg, client, conn)
    }

    pub fn open_with_db_path(
        cfg: FocusDndConfig,
        client: TrilogyDualClient,
        db_path: impl AsRef<Path>,
    ) -> Result<Self> {
        let conn = Connection::open(db_path.as_ref())?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5_000)?;
        Self::with_connection(cfg, client, conn)
    }

    pub fn with_connection(
        cfg: FocusDndConfig,
        client: TrilogyDualClient,
        conn: Connection,
    ) -> Result<Self> {
        conn.execute_batch(DND_LEASE_SCHEMA_SQL)
            .context("init trilogy_dnd_policy_leases schema")?;
        Ok(Self {
            cfg,
            client,
            conn: Arc::new(Mutex::new(conn)),
            manual_override: Arc::new(Mutex::new(None)),
            cached_status: Arc::new(Mutex::new(ActiveGateStatus {
                mode: NotificationGateMode::Open,
                active_cal_event_id: None,
                active_cal_event_title: None,
                release_at_ms: None,
                leased_hub_conversations: 0,
                rationale: "initialized open".to_owned(),
            })),
        })
    }

    /// Set or clear an explicit operator DND / Open override for `duration_mins`.
    pub fn set_manual_override(
        &self,
        mode: Option<NotificationGateMode>,
        duration_mins: u32,
        reason: &str,
        now_ms: i64,
    ) -> ActiveGateStatus {
        let mut ov = self.manual_override.lock().unwrap_or_else(|e| e.into_inner());
        match mode {
            Some(m) => {
                let until = now_ms.saturating_add(i64::from(duration_mins.clamp(1, 1_440)) * 60_000);
                *ov = Some(ManualOverride {
                    mode: m,
                    until_ms: until,
                    reason: reason.to_owned(),
                });
            }
            None => *ov = None,
        }
        drop(ov);
        self.evaluate_gate_from_events(&[], now_ms)
    }

    pub fn current_status(&self) -> ActiveGateStatus {
        self.cached_status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Compute the active [`ActiveGateStatus`] at `now_ms` from `cal_events` and local quiet hours.
    pub fn evaluate_gate_from_events(
        &self,
        cal_events: &[CalendarEvent],
        now_ms: i64,
    ) -> ActiveGateStatus {
        let leased_count = self.active_lease_count();

        // 1. Check unexpired manual operator override first.
        {
            let mut ov = self.manual_override.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(ref m) = *ov {
                if m.until_ms > now_ms {
                    let st = ActiveGateStatus {
                        mode: m.mode,
                        active_cal_event_id: None,
                        active_cal_event_title: None,
                        release_at_ms: Some(m.until_ms),
                        leased_hub_conversations: leased_count,
                        rationale: format!("manual override: {}", m.reason),
                    };
                    *self.cached_status.lock().unwrap_or_else(|e| e.into_inner()) = st.clone();
                    return st;
                }
                *ov = None;
            }
        }

        // 2. Check active `aumn-cal` confirmed events covering `now_ms`.
        let active_timed: Vec<&CalendarEvent> = cal_events
            .iter()
            .filter(|e| {
                !e.all_day
                    && e.status == "confirmed"
                    && e.start_at_ms <= now_ms
                    && now_ms < e.end_at_ms
            })
            .collect();

        if let Some(focus_ev) = active_timed.iter().find(|e| {
            e.category == "focus"
                || e.title.to_lowercase().contains("focus")
                || e.title.to_lowercase().contains("deep work")
                || e.title.contains("专注")
        }) {
            let st = ActiveGateStatus {
                mode: NotificationGateMode::FocusDeepWorkBatch,
                active_cal_event_id: Some(focus_ev.id.clone()),
                active_cal_event_title: Some(focus_ev.title.clone()),
                release_at_ms: Some(focus_ev.end_at_ms),
                leased_hub_conversations: leased_count,
                rationale: format!("active focus block `{}`", focus_ev.title),
            };
            *self.cached_status.lock().unwrap_or_else(|e| e.into_inner()) = st.clone();
            return st;
        }

        if let Some(mtg_ev) = active_timed.first() {
            let st = ActiveGateStatus {
                mode: NotificationGateMode::ActiveMeetingDnd,
                active_cal_event_id: Some(mtg_ev.id.clone()),
                active_cal_event_title: Some(mtg_ev.title.clone()),
                release_at_ms: Some(mtg_ev.end_at_ms),
                leased_hub_conversations: leased_count,
                rationale: format!("in active meeting `{}`", mtg_ev.title),
            };
            *self.cached_status.lock().unwrap_or_else(|e| e.into_inner()) = st.clone();
            return st;
        }

        // 3. Check local nighttime quiet hours.
        if self.cfg.enable_quiet_hours
            && let Some(wake_ms) = compute_quiet_hours_release_ms(
                now_ms,
                &self.cfg.timezone,
                self.cfg.quiet_start_min_of_day,
                self.cfg.quiet_end_min_of_day,
            )
        {
            let st = ActiveGateStatus {
                mode: NotificationGateMode::QuietHoursSleep,
                active_cal_event_id: None,
                active_cal_event_title: None,
                release_at_ms: Some(wake_ms),
                leased_hub_conversations: leased_count,
                rationale: "local nighttime quiet hours".to_owned(),
            };
            *self.cached_status.lock().unwrap_or_else(|e| e.into_inner()) = st.clone();
            return st;
        }

        let st = ActiveGateStatus {
            mode: NotificationGateMode::Open,
            active_cal_event_id: None,
            active_cal_event_title: None,
            release_at_ms: None,
            leased_hub_conversations: leased_count,
            rationale: "no active focus block, meeting, or quiet window".to_owned(),
        };
        *self.cached_status.lock().unwrap_or_else(|e| e.into_inner()) = st.clone();
        st
    }

    /// Evaluate whether an inbound `aumn-hub` message should deliver immediately, pierce DND as
    /// Break-Glass (VIP sender, `"priority"` policy, or imminent room/link change for the current meeting!),
    /// or be held in batch until `release_at_ms`.
    pub fn classify_event_delivery(
        &self,
        event: &InboxEvent,
        now_ms: i64,
    ) -> GateRoutingDecision {
        let gate = self.current_status();
        if !gate.mode.is_gated() {
            return GateRoutingDecision::DeliverImmediately {
                reason: "gate is open".to_owned(),
            };
        }

        // Check Break-Glass override rules:
        if event.policy.as_deref() == Some("priority") {
            return GateRoutingDecision::PierceDndBreakGlass {
                pierce_reason: "conversation has `priority` policy".to_owned(),
            };
        }
        for sender in [event.sender_id.as_deref(), event.sender_name.as_deref()]
            .into_iter()
            .flatten()
        {
            if self
                .cfg
                .vip_break_glass_senders
                .iter()
                .any(|vip| vip.eq_ignore_ascii_case(sender))
            {
                return GateRoutingDecision::PierceDndBreakGlass {
                    pierce_reason: format!("VIP break-glass sender `{sender}`"),
                };
            }
        }

        let body_l = event.body.to_lowercase();
        if gate.mode == NotificationGateMode::ActiveMeetingDnd
            && (body_l.contains("zoom.us")
                || body_l.contains("meet.google.com")
                || body_l.contains("running late")
                || body_l.contains("waiting in lobby")
                || event.body.contains("会议链接")
                || event.body.contains("进不来"))
        {
            return GateRoutingDecision::PierceDndBreakGlass {
                pierce_reason: "live meeting coordinate / lobby update during active meeting".to_owned(),
            };
        }

        GateRoutingDecision::HoldForDigestBatch {
            release_at_ms: gate.release_at_ms.unwrap_or(now_ms + 30 * 60_000),
            mode: gate.mode,
        }
    }

    /// Synchronize temporary `"digest_only"` leases on `aumn-hub` normal group channels during
    /// active focus blocks, and restore original policies as soon as focus blocks end!
    pub async fn sync_with_services(
        &self,
        cal_events: &[CalendarEvent],
        hub_conversations: &[ConversationRecord],
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<ActiveGateStatus> {
        let mut status = self.evaluate_gate_from_events(cal_events, now_ms);
        if !self.cfg.sync_hub_group_digest_leases || !self.client.config().hub.enabled {
            return Ok(status);
        }

        if status.mode == NotificationGateMode::FocusDeepWorkBatch
            && let (Some(ev_id), Some(release_ms)) =
                (status.active_cal_event_id.clone(), status.release_at_ms)
        {
            for conv in hub_conversations {
                if conv.policy == "normal" && matches!(conv.chat_type.as_str(), "group" | "channel")
                {
                    let lease_key = format!("{}:{}", conv.source, conv.conversation_id);
                    if self.has_lease(&lease_key)? {
                        continue;
                    }
                    let _ = self
                        .client
                        .patch_hub_conversation_resilient(
                            &conv.source,
                            &conv.conversation_id,
                            Some("digest_only"),
                            None,
                            Some(format!("dnd_lease:{lease_key}:{ev_id}")),
                            trace,
                        )
                        .await?;
                    self.record_lease(
                        &lease_key,
                        &conv.source,
                        &conv.conversation_id,
                        &conv.policy,
                        "digest_only",
                        &ev_id,
                        release_ms,
                        now_ms,
                    )?;
                }
            }
        } else {
            // Focus block ended -> restore all expired or active focus leases back to their original policy!
            let due_leases = self.drain_restorable_leases(now_ms, status.mode != NotificationGateMode::FocusDeepWorkBatch)?;
            for (lease_key, src, cid, prev_policy) in due_leases {
                let _ = self
                    .client
                    .patch_hub_conversation_resilient(
                        &src,
                        &cid,
                        Some(&prev_policy),
                        None,
                        Some(format!("dnd_restore:{lease_key}:{now_ms}")),
                        trace,
                    )
                    .await?;
            }
        }

        status.leased_hub_conversations = self.active_lease_count();
        *self.cached_status.lock().unwrap_or_else(|e| e.into_inner()) = status.clone();
        Ok(status)
    }

    fn active_lease_count(&self) -> usize {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .query_row("SELECT COUNT(*) FROM trilogy_dnd_policy_leases", [], |r| {
                r.get::<_, i64>(0)
            })
            .unwrap_or(0)
            .max(0) as usize
    }

    fn has_lease(&self, lease_key: &str) -> Result<bool> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let cnt: i64 = guard.query_row(
            "SELECT COUNT(*) FROM trilogy_dnd_policy_leases WHERE lease_key = ?1",
            [lease_key],
            |r| r.get(0),
        )?;
        Ok(cnt > 0)
    }

    #[allow(clippy::too_many_arguments)]
    fn record_lease(
        &self,
        lease_key: &str,
        source: &str,
        cid: &str,
        prev_policy: &str,
        leased_policy: &str,
        event_id: &str,
        expires_at_ms: i64,
        now_ms: i64,
    ) -> Result<()> {
        self.conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_dnd_policy_leases (
                lease_key, hub_source, hub_conversation_id, previous_policy, leased_policy,
                reason_event_id, expires_at_ms, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8) ON CONFLICT(lease_key) DO NOTHING",
            params![lease_key, source, cid, prev_policy, leased_policy, event_id, expires_at_ms, now_ms],
        )?;
        Ok(())
    }

    fn drain_restorable_leases(
        &self,
        now_ms: i64,
        restore_all: bool,
    ) -> Result<Vec<(String, String, String, String)>> {
        let mut guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let tx = guard.transaction()?;
        let rows: Vec<(String, String, String, String)> = if restore_all {
            let mut stmt = tx.prepare(
                "SELECT lease_key, hub_source, hub_conversation_id, previous_policy FROM trilogy_dnd_policy_leases",
            )?;
            let v = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            v
        } else {
            let mut stmt = tx.prepare(
                "SELECT lease_key, hub_source, hub_conversation_id, previous_policy
                 FROM trilogy_dnd_policy_leases WHERE expires_at_ms <= ?1",
            )?;
            let v = stmt
                .query_map([now_ms], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            v
        };
        for (k, _, _, _) in &rows {
            tx.execute("DELETE FROM trilogy_dnd_policy_leases WHERE lease_key = ?1", [k])?;
        }
        tx.commit()?;
        Ok(rows)
    }
}

fn compute_quiet_hours_release_ms(
    now_ms: i64,
    tz_name: &str,
    quiet_start_mod: i32,
    quiet_end_mod: i32,
) -> Option<i64> {
    let tz = TimeZone::get(tz_name).unwrap_or(TimeZone::UTC);
    let z = Timestamp::from_millisecond(now_ms).ok()?.to_zoned(tz.clone());
    let cur_mod = i32::from(z.hour()) * 60 + i32::from(z.minute());

    let in_quiet = if quiet_start_mod > quiet_end_mod {
        // Cross-midnight window (e.g., 23:00 .. 07:30)
        cur_mod >= quiet_start_mod || cur_mod < quiet_end_mod
    } else {
        cur_mod >= quiet_start_mod && cur_mod < quiet_end_mod
    };
    if !in_quiet {
        return None;
    }

    let wake_date = if quiet_start_mod > quiet_end_mod && cur_mod >= quiet_start_mod {
        z.date().tomorrow().ok()?
    } else {
        z.date()
    };
    let wake_h = (quiet_end_mod / 60) as i8;
    let wake_m = (quiet_end_mod % 60) as i8;
    let wake_z = wake_date.at(wake_h, wake_m, 0, 0).to_zoned(tz).ok()?;
    Some(wake_z.timestamp().as_millisecond())
}
