//! Cross-Service SLA Watchdog & Progressive Escalation Engine (`SlaEscalationEngine`).
//!
//! Monitors 4 high-accountability SLA classes across `aumn-hub`, `aumn-cal`, and `agent.db`:
//! 1. Unanswered VIP / `"priority"` `aumn-hub` messages exceeding response SLA
//! 2. Overdue P0/P1 `aumn-cal` `CalTodo` deliverables
//! 3. Breached `WaitingOnTrackerDraft` external commitments (`now_ms > sla_followup_at_ms`)
//! 4. Unconfirmed `tentative` `aumn-cal` meetings starting within `tentative_confirm_sla_mins`
//!
//! Suppresses alert storms via SQLite progressive tier tracking (`Warning -> Breached -> Critical`)
//! and per-tier cooldown hysteresis.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::cal_client::{CalTodo, CalendarEvent};
use crate::inbox_client::InboxEvent;
use crate::trilogy_federation::inbox_to_cal::WaitingOnTrackerDraft;
use crate::trilogy_federation::transport::{
    AgentWakeupEnvelope, CausalTraceContext, WakeupSeverity, WakeupTriggerKind,
};

const MINUTE_MS: i64 = 60_000;

const SLA_WATCHDOG_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS trilogy_sla_escalations (
    sla_key             TEXT PRIMARY KEY,
    domain              TEXT NOT NULL,
    highest_tier        INTEGER NOT NULL,
    last_notified_at_ms INTEGER NOT NULL,
    resolved_at_ms      INTEGER
);
";

/// Progressive escalation tier for an SLA target.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlaBreachTier {
    ApproachingWarning,
    Breached,
    CriticalEscalation,
}

impl SlaBreachTier {
    pub const fn ordinal(self) -> i64 {
        match self {
            Self::ApproachingWarning => 1,
            Self::Breached => 2,
            Self::CriticalEscalation => 3,
        }
    }

    pub const fn to_wakeup_severity(self) -> WakeupSeverity {
        match self {
            Self::ApproachingWarning => WakeupSeverity::Notice,
            Self::Breached => WakeupSeverity::Urgent,
            Self::CriticalEscalation => WakeupSeverity::Critical,
        }
    }
}

/// Domain category of an audited SLA breach.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SlaDomain {
    VipInboxResponse,
    HighPriorityCalTodo,
    WaitingOnCounterparty,
    UnconfirmedImminentMeeting,
}

impl SlaDomain {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::VipInboxResponse => "vip_inbox_response",
            Self::HighPriorityCalTodo => "high_priority_cal_todo",
            Self::WaitingOnCounterparty => "waiting_on_counterparty",
            Self::UnconfirmedImminentMeeting => "unconfirmed_imminent_meeting",
        }
    }
}

/// Single detected SLA risk or breach item with a suggested follow-up nudge draft.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SlaFinding {
    pub sla_key: String,
    pub domain: SlaDomain,
    pub tier: SlaBreachTier,
    pub entity_ref: String,
    pub headline: String,
    pub overdue_by_mins: i64,
    pub suggested_nudge_draft: Option<String>,
    pub newly_escalated: bool,
}

/// Result of an SLA audit sweep across all 3 Trilogy services.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SlaAuditSweepReport {
    pub findings: Vec<SlaFinding>,
    pub emitted_wakeups: Vec<AgentWakeupEnvelope>,
    pub suppressed_by_cooldown: usize,
    pub evaluated_at_ms: i64,
}

/// Tunable thresholds for [`SlaEscalationEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SlaPolicyConfig {
    /// Target response time (minutes) for VIP / `"priority"` `aumn-hub` messages (default: `45`).
    pub vip_inbox_reply_sla_mins: i64,
    /// Lead time (minutes) before meeting start by which `tentative` proposals must be confirmed (default: `90`).
    pub tentative_confirm_sla_mins: i64,
    /// Minimum cooldown (minutes) before re-notifying at the exact same tier (default: `180`).
    pub same_tier_cooldown_mins: i64,
    pub vip_senders: BTreeSet<String>,
    pub self_aliases: BTreeSet<String>,
}

impl Default for SlaPolicyConfig {
    fn default() -> Self {
        Self {
            vip_inbox_reply_sla_mins: 45,
            tentative_confirm_sla_mins: 90,
            same_tier_cooldown_mins: 180,
            vip_senders: BTreeSet::new(),
            self_aliases: BTreeSet::from(["aumn-agent-trilogy".to_owned()]),
        }
    }
}

/// Stateful progressive SLA watchdog across `aumn-hub`, `aumn-cal`, and `agent.db`.
#[derive(Clone)]
pub struct SlaEscalationEngine {
    cfg: SlaPolicyConfig,
    conn: Arc<Mutex<Connection>>,
}

impl SlaEscalationEngine {
    pub fn new(cfg: SlaPolicyConfig) -> Result<Self> {
        Self::with_connection(cfg, Connection::open_in_memory()?)
    }

    pub fn open_with_db_path(cfg: SlaPolicyConfig, db_path: impl AsRef<Path>) -> Result<Self> {
        let conn = Connection::open(db_path.as_ref())?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5_000)?;
        Self::with_connection(cfg, conn)
    }

    pub fn with_connection(cfg: SlaPolicyConfig, conn: Connection) -> Result<Self> {
        conn.execute_batch(SLA_WATCHDOG_SCHEMA_SQL)
            .context("init trilogy_sla_escalations schema")?;
        Ok(Self {
            cfg,
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    pub fn config(&self) -> &SlaPolicyConfig {
        &self.cfg
    }

    /// Audit all 4 cross-service SLA domains and emit de-duplicated `AgentWakeupEnvelope`s
    /// for newly escalated or cooldown-expired breaches.
    pub fn audit_all(
        &self,
        hub_messages: &[InboxEvent],
        cal_events: &[CalendarEvent],
        cal_todos: &[CalTodo],
        waiting_trackers: &[WaitingOnTrackerDraft],
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<SlaAuditSweepReport> {
        let mut candidates = Vec::new();
        self.collect_vip_inbox_slas(hub_messages, now_ms, &mut candidates);
        self.collect_todo_slas(cal_todos, now_ms, &mut candidates);
        self.collect_waiting_tracker_slas(waiting_trackers, now_ms, &mut candidates);
        self.collect_tentative_meeting_slas(cal_events, now_ms, &mut candidates);

        let cooldown_ms = self.cfg.same_tier_cooldown_mins.max(15) * MINUTE_MS;
        let mut findings = Vec::with_capacity(candidates.len());
        let mut wakeups = Vec::new();
        let mut suppressed = 0usize;

        for mut item in candidates {
            let should_emit = self.record_and_check_hysteresis(
                &item.sla_key,
                item.domain,
                item.tier,
                cooldown_ms,
                now_ms,
            )?;
            item.newly_escalated = should_emit;
            if should_emit {
                let mut md = format!("**{}** (tier `{:?}`)\n", item.headline, item.tier);
                if item.overdue_by_mins > 0 {
                    md.push_str(&format!("- Overdue by: `{}m`\n", item.overdue_by_mins));
                }
                if let Some(ref draft) = item.suggested_nudge_draft {
                    md.push_str(&format!("- Suggested follow-up: _{draft}_\n"));
                }
                wakeups.push(AgentWakeupEnvelope {
                    wakeup_id: format!("wk_sla_{}", Uuid::now_v7().simple()),
                    dedup_key: format!("sla:{}:t{}", item.sla_key, item.tier.ordinal()),
                    source_service: "aumn-agent".to_owned(),
                    trigger_kind: WakeupTriggerKind::SlaEscalation,
                    severity: item.tier.to_wakeup_severity(),
                    headline: item.headline.clone(),
                    markdown_summary: md,
                    entity_refs: vec![item.entity_ref.clone()],
                    payload: serde_json::to_value(&item).unwrap_or_default(),
                    created_at_ms: now_ms,
                    trace_context: Some(trace.clone()),
                });
            } else {
                suppressed += 1;
            }
            findings.push(item);
        }

        findings.sort_by(|a, b| {
            b.tier
                .cmp(&a.tier)
                .then_with(|| b.overdue_by_mins.cmp(&a.overdue_by_mins))
        });

        Ok(SlaAuditSweepReport {
            findings,
            emitted_wakeups: wakeups,
            suppressed_by_cooldown: suppressed,
            evaluated_at_ms: now_ms,
        })
    }

    fn collect_vip_inbox_slas(
        &self,
        hub_messages: &[InboxEvent],
        now_ms: i64,
        out: &mut Vec<SlaFinding>,
    ) {
        let mut latest_self_ts_by_conv = std::collections::BTreeMap::<(String, String), i64>::new();
        for ev in hub_messages {
            let sender = ev.sender_id.as_deref().or(ev.sender_name.as_deref()).unwrap_or("");
            if self
                .cfg
                .self_aliases
                .iter()
                .any(|a| a.eq_ignore_ascii_case(sender))
                && let Some(cid) = ev.conversation_id.as_deref()
            {
                let ts = ev.occurred_at_ms.unwrap_or(ev.received_at_ms);
                let e = latest_self_ts_by_conv
                    .entry((ev.source.clone(), cid.to_owned()))
                    .or_insert(0);
                *e = (*e).max(ts);
            }
        }

        let sla_mins = self.cfg.vip_inbox_reply_sla_mins.max(10);
        for ev in hub_messages {
            let sender = ev
                .sender_id
                .as_deref()
                .or(ev.sender_name.as_deref())
                .unwrap_or("unknown");
            let is_vip = ev.policy.as_deref() == Some("priority")
                || self
                    .cfg
                    .vip_senders
                    .iter()
                    .any(|v| v.eq_ignore_ascii_case(sender));
            if !is_vip {
                continue;
            }
            let ts = ev.occurred_at_ms.unwrap_or(ev.received_at_ms);
            let answered = ev
                .conversation_id
                .as_deref()
                .and_then(|cid| latest_self_ts_by_conv.get(&(ev.source.clone(), cid.to_owned())))
                .is_some_and(|&self_ts| self_ts > ts);
            if answered {
                continue;
            }

            let age_mins = (now_ms - ts) / MINUTE_MS;
            let tier = if age_mins >= sla_mins * 3 {
                SlaBreachTier::CriticalEscalation
            } else if age_mins >= sla_mins {
                SlaBreachTier::Breached
            } else if age_mins >= (sla_mins * 3) / 4 {
                SlaBreachTier::ApproachingWarning
            } else {
                continue;
            };

            out.push(SlaFinding {
                sla_key: format!("hub_vip:{}", ev.id),
                domain: SlaDomain::VipInboxResponse,
                tier,
                entity_ref: format!("aumn-hub:{}", ev.id),
                headline: format!("Unanswered VIP {} message from {sender} ({age_mins}m old)", ev.source),
                overdue_by_mins: age_mins - sla_mins,
                suggested_nudge_draft: Some(format!(
                    "Hi {sender}, received your note — reviewing now and will share a full update shortly."
                )),
                newly_escalated: false,
            });
        }
    }

    fn collect_todo_slas(&self, todos: &[CalTodo], now_ms: i64, out: &mut Vec<SlaFinding>) {
        for td in todos.iter().filter(|t| t.status == "todo" && t.priority <= 2) {
            let Some(due_ms) = td.due_at_ms else {
                continue;
            };
            let overdue_mins = (now_ms - due_ms) / MINUTE_MS;
            let tier = if overdue_mins >= 180 && td.priority == 1 {
                SlaBreachTier::CriticalEscalation
            } else if overdue_mins >= 0 {
                SlaBreachTier::Breached
            } else if overdue_mins >= -30 {
                SlaBreachTier::ApproachingWarning
            } else {
                continue;
            };

            out.push(SlaFinding {
                sla_key: format!("cal_todo:{}", td.id),
                domain: SlaDomain::HighPriorityCalTodo,
                tier,
                entity_ref: format!("todo:{}", td.id),
                headline: format!("P{} Todo SLA: `{}`", td.priority, td.title),
                overdue_by_mins: overdue_mins,
                suggested_nudge_draft: None,
                newly_escalated: false,
            });
        }
    }

    fn collect_waiting_tracker_slas(
        &self,
        trackers: &[WaitingOnTrackerDraft],
        now_ms: i64,
        out: &mut Vec<SlaFinding>,
    ) {
        for wt in trackers.iter().filter(|w| w.status == "active") {
            let overdue_mins = (now_ms - wt.sla_followup_at_ms) / MINUTE_MS;
            let tier = if overdue_mins >= 24 * 60 {
                SlaBreachTier::CriticalEscalation
            } else if overdue_mins >= 0 {
                SlaBreachTier::Breached
            } else if overdue_mins >= -60 {
                SlaBreachTier::ApproachingWarning
            } else {
                continue;
            };

            out.push(SlaFinding {
                sla_key: format!("wait_trk:{}", wt.item_id),
                domain: SlaDomain::WaitingOnCounterparty,
                tier,
                entity_ref: format!("tracking:{}", wt.item_id),
                headline: format!("Waiting-On SLA ({}) — `{}`", wt.counterparty, wt.title),
                overdue_by_mins: overdue_mins,
                suggested_nudge_draft: Some(format!(
                    "Hi {}, friendly follow-up on `{}` — any update on timing?",
                    wt.counterparty, wt.title
                )),
                newly_escalated: false,
            });
        }
    }

    fn collect_tentative_meeting_slas(
        &self,
        events: &[CalendarEvent],
        now_ms: i64,
        out: &mut Vec<SlaFinding>,
    ) {
        let confirm_sla = self.cfg.tentative_confirm_sla_mins.max(15);
        for ev in events.iter().filter(|e| !e.all_day && e.status == "tentative") {
            let mins_left = (ev.start_at_ms - now_ms) / MINUTE_MS;
            if mins_left < -15 || mins_left > confirm_sla {
                continue;
            }
            let tier = if mins_left <= 15 {
                SlaBreachTier::CriticalEscalation
            } else if mins_left <= 45 {
                SlaBreachTier::Breached
            } else {
                SlaBreachTier::ApproachingWarning
            };
            out.push(SlaFinding {
                sla_key: format!("tentative_ev:{}:v{}", ev.id, ev.version),
                domain: SlaDomain::UnconfirmedImminentMeeting,
                tier,
                entity_ref: format!("event:{}", ev.id),
                headline: format!("Unconfirmed Meeting `{}` starts in {mins_left}m", ev.title),
                overdue_by_mins: confirm_sla - mins_left,
                suggested_nudge_draft: None,
                newly_escalated: false,
            });
        }
    }

    fn record_and_check_hysteresis(
        &self,
        sla_key: &str,
        domain: SlaDomain,
        tier: SlaBreachTier,
        cooldown_ms: i64,
        now_ms: i64,
    ) -> Result<bool> {
        let guard = self.conn.lock().unwrap_or_else(|e| e.into_inner());
        let existing: Option<(i64, i64)> = guard
            .query_row(
                "SELECT highest_tier, last_notified_at_ms FROM trilogy_sla_escalations WHERE sla_key = ?1",
                [sla_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;

        let tier_num = tier.ordinal();
        let should_notify = match existing {
            None => true,
            Some((prev_tier, last_ts)) => {
                tier_num > prev_tier || now_ms.saturating_sub(last_ts) >= cooldown_ms
            }
        };

        if should_notify {
            guard.execute(
                "INSERT INTO trilogy_sla_escalations (sla_key, domain, highest_tier, last_notified_at_ms, resolved_at_ms)
                 VALUES (?1, ?2, ?3, ?4, NULL)
                 ON CONFLICT(sla_key) DO UPDATE SET
                    highest_tier = MAX(trilogy_sla_escalations.highest_tier, excluded.highest_tier),
                    last_notified_at_ms = excluded.last_notified_at_ms,
                    resolved_at_ms = NULL",
                params![sla_key, domain.as_str(), tier_num, now_ms],
            )?;
        }
        Ok(should_notify)
    }
}
