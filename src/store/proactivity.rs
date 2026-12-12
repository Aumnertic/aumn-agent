use anyhow::Result;
use rusqlite::{OptionalExtension, Row, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use uuid::Uuid;

use super::{
    NewWakeupEvent, OutboundDeliveryRecord, PRIORITY_OUTBOX, PRIORITY_URGENT_HOOK,
    PRIORITY_WORKER_HANDOFF, Store, TrackingResearchRun, ValidatedProposedTrackedUpdate,
    insert_delivery, now_ms,
};
use crate::main_agent::StoredChatReply;

pub const PROACTIVE_RESEARCH_EVENT_PREFIX: &str = "proactive_research:";
pub const PROACTIVITY_DELIVERY_EVENT_PREFIX: &str = "proactivity_delivery:";
pub const OUTBOX_PROACTIVITY_PREFIX: &str = "outbox_proact:";
const KV_DAILY_GLOBAL_RESEARCH: &str = "proactive_research.daily_global";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProactiveResearchState {
    pub subject_key: String,
    pub subject_kind: String,
    pub subject_id: String,
    pub consecutive_no_progress: i64,
    pub cooldown_until_ms: i64,
    pub last_checked_at_ms: Option<i64>,
    pub last_progress_at_ms: Option<i64>,
    pub last_clue_marker: Option<String>,
    pub daily_date: String,
    pub daily_run_count: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProactivityReportRecord {
    pub report_id: String,
    pub source_kind: String,
    pub trigger_kind: String,
    pub tracked_item_id: Option<String>,
    pub goal_id: Option<String>,
    pub title: String,
    pub report_markdown: String,
    pub artifacts_json: String,
    pub proposals_json: String,
    pub appended_updates: usize,
    pub urgent: bool,
    pub target_channel: Option<String>,
    pub target_chat_id: Option<String>,
    pub delivery_status: String,
    pub decision: Option<String>,
    pub decision_reason: String,
    pub defer_until_ms: Option<i64>,
    pub defer_condition: Option<String>,
    pub delivery_id: Option<String>,
    pub created_at_ms: i64,
    pub decided_at_ms: Option<i64>,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone)]
pub struct NewProactivityReport {
    pub report_id: String,
    pub source_kind: String,
    pub trigger_kind: String,
    pub tracked_item_id: Option<String>,
    pub goal_id: Option<String>,
    pub title: String,
    pub report_markdown: String,
    pub artifacts_json: String,
    pub proposals_json: String,
    pub appended_updates: usize,
    pub urgent: bool,
    pub target_channel: Option<String>,
    pub target_chat_id: Option<String>,
}

#[derive(Debug, Clone)]
pub enum StagedTrackingResearchOutcome {
    InactiveAbort(TrackingResearchRun),
    Staged {
        appended_updates: usize,
        update_ids: Vec<String>,
        current_state: String,
        item_title: String,
        origin_channel: Option<String>,
        origin_chat_id: Option<String>,
    },
}

pub fn research_subject_key(subject_kind: &str, subject_id: &str) -> String {
    let prefix = match subject_kind {
        "tracked_item" => "item",
        "cal_goal" => "goal",
        _ => "ambient",
    };
    format!("{prefix}:{subject_id}")
}

pub fn clean_non_empty_opt(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
}

const STATE_COLS: &str = "subject_key, subject_kind, subject_id, consecutive_no_progress,
    cooldown_until_ms, last_checked_at_ms, last_progress_at_ms, last_clue_marker,
    daily_date, daily_run_count, updated_at_ms";

const PROACT_REPORT_COLS: &str = "report_id, source_kind, trigger_kind, tracked_item_id, goal_id,
    title, report_markdown, artifacts_json, proposals_json, appended_updates, urgent,
    target_channel, target_chat_id, delivery_status, decision, decision_reason,
    defer_until_ms, defer_condition, delivery_id, created_at_ms, decided_at_ms, updated_at_ms";

fn read_research_state(row: &Row<'_>) -> rusqlite::Result<ProactiveResearchState> {
    Ok(ProactiveResearchState {
        subject_key: row.get(0)?,
        subject_kind: row.get(1)?,
        subject_id: row.get(2)?,
        consecutive_no_progress: row.get(3)?,
        cooldown_until_ms: row.get(4)?,
        last_checked_at_ms: row.get(5)?,
        last_progress_at_ms: row.get(6)?,
        last_clue_marker: row.get(7)?,
        daily_date: row.get(8)?,
        daily_run_count: row.get(9)?,
        updated_at_ms: row.get(10)?,
    })
}

fn read_proactivity_report(row: &Row<'_>) -> rusqlite::Result<ProactivityReportRecord> {
    Ok(ProactivityReportRecord {
        report_id: row.get(0)?,
        source_kind: row.get(1)?,
        trigger_kind: row.get(2)?,
        tracked_item_id: row.get(3)?,
        goal_id: row.get(4)?,
        title: row.get(5)?,
        report_markdown: row.get(6)?,
        artifacts_json: row.get(7)?,
        proposals_json: row.get(8)?,
        appended_updates: row.get::<_, i64>(9)?.max(0) as usize,
        urgent: row.get::<_, i64>(10)? != 0,
        target_channel: row.get::<_, Option<String>>(11)?.and_then(|s| clean_non_empty_opt(Some(&s))),
        target_chat_id: row.get::<_, Option<String>>(12)?.and_then(|s| clean_non_empty_opt(Some(&s))),
        delivery_status: row.get(13)?,
        decision: row.get(14)?,
        decision_reason: row.get(15)?,
        defer_until_ms: row.get(16)?,
        defer_condition: row.get(17)?,
        delivery_id: row.get(18)?,
        created_at_ms: row.get(19)?,
        decided_at_ms: row.get(20)?,
        updated_at_ms: row.get(21)?,
    })
}

pub(crate) fn enroll_proactive_research_in_tx(
    tx: &Transaction<'_>,
    subject_kind: &str,
    subject_id: &str,
    now: i64,
) -> Result<()> {
    let key = research_subject_key(subject_kind, subject_id);
    tx.execute(
        "INSERT INTO proactive_research_state (
            subject_key, subject_kind, subject_id, consecutive_no_progress,
            cooldown_until_ms, last_checked_at_ms, last_progress_at_ms,
            last_clue_marker, daily_date, daily_run_count, updated_at_ms
         ) VALUES (?1, ?2, ?3, 0, 0, NULL, ?4, NULL, '', 0, ?4)
         ON CONFLICT(subject_key) DO NOTHING",
        params![key, subject_kind, subject_id, now],
    )?;
    Ok(())
}

#[derive(Debug, Eq, Hash, PartialEq)]
pub(crate) struct BriefingReport {
    scheduled: bool,
    id: String,
    pub title: String,
    pub markdown: String,
    pub created_at_ms: i64,
    updated_at_ms: i64,
}

impl Store {
    pub fn enroll_proactive_research_subject(
        &self,
        subject_kind: &str,
        subject_id: &str,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        enroll_proactive_research_in_tx(&tx, subject_kind, subject_id, now)?;
        tx.commit()?;
        Ok(())
    }

    pub fn reset_proactive_research_cooldown(
        &self,
        subject_kind: &str,
        subject_id: &str,
        clue_marker: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let key = research_subject_key(subject_kind, subject_id);
        let marker = clean_non_empty_opt(clue_marker);
        self.lock().execute(
            "INSERT INTO proactive_research_state (
                subject_key, subject_kind, subject_id, consecutive_no_progress,
                cooldown_until_ms, last_checked_at_ms, last_progress_at_ms,
                last_clue_marker, daily_date, daily_run_count, updated_at_ms
             ) VALUES (?1, ?2, ?3, 0, 0, NULL, ?4, ?5, '', 0, ?4)
             ON CONFLICT(subject_key) DO UPDATE SET
                consecutive_no_progress = 0,
                cooldown_until_ms = 0,
                last_clue_marker = COALESCE(?5, proactive_research_state.last_clue_marker),
                updated_at_ms = ?4",
            params![key, subject_kind, subject_id, now, marker],
        )?;
        Ok(())
    }

    pub fn delete_proactive_research_subject(
        &self,
        subject_kind: &str,
        subject_id: &str,
    ) -> Result<()> {
        let key = research_subject_key(subject_kind, subject_id);
        self.lock().execute(
            "DELETE FROM proactive_research_state WHERE subject_key = ?1",
            [key],
        )?;
        Ok(())
    }

    pub fn get_proactive_research_state(
        &self,
        subject_kind: &str,
        subject_id: &str,
    ) -> Result<Option<ProactiveResearchState>> {
        let key = research_subject_key(subject_kind, subject_id);
        Ok(self
            .lock()
            .query_row(
                &format!(
                    "SELECT {STATE_COLS} FROM proactive_research_state WHERE subject_key = ?1"
                ),
                [key],
                read_research_state,
            )
            .optional()?)
    }

    pub fn list_proactive_research_states(&self) -> Result<Vec<ProactiveResearchState>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {STATE_COLS} FROM proactive_research_state ORDER BY cooldown_until_ms ASC, updated_at_ms ASC"
        ))?;
        let rows = stmt.query_map([], read_research_state)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    fn daily_count(conn: &rusqlite::Connection, daily_date: &str) -> Result<usize> {
        let raw: Option<String> = conn
            .query_row(
                "SELECT value_json FROM runtime_kv WHERE key = ?1",
                [KV_DAILY_GLOBAL_RESEARCH],
                |r| r.get(0),
            )
            .optional()?;
        Ok(raw
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .filter(|v| v["date"].as_str() == Some(daily_date))
            .and_then(|v| v["count"].as_u64())
            .unwrap_or_default() as usize)
    }

    pub fn global_proactive_research_runs_on_date(&self, daily_date: &str) -> Result<usize> {
        Self::daily_count(&self.lock(), daily_date)
    }

    fn take_daily_budget_in(tx: &Transaction<'_>, date: &str, limit: usize) -> Result<bool> {
        let count = Self::daily_count(tx, date)?;
        if count >= limit {
            return Ok(false);
        }
        Self::set_kv_in(
            tx,
            KV_DAILY_GLOBAL_RESEARCH,
            &json!({ "date": date, "count": count + 1 }).to_string(),
        )?;
        Ok(true)
    }

    pub(crate) fn take_research_budget(&self, date: &str, limit: usize) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let ok = Self::take_daily_budget_in(&tx, date, limit)?;
        tx.commit()?;
        Ok(ok)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn record_proactive_research_attempt(
        &self,
        subject_kind: &str,
        subject_id: &str,
        made_progress: bool,
        clue_marker: Option<&str>,
        daily_date: &str,
        base_cooldown_secs: u64,
        max_cooldown_secs: u64,
        increment_global: bool,
        now: i64,
    ) -> Result<ProactiveResearchState> {
        let key = research_subject_key(subject_kind, subject_id);
        let marker = clean_non_empty_opt(clue_marker);
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let existing = tx
            .query_row(
                &format!(
                    "SELECT {STATE_COLS} FROM proactive_research_state WHERE subject_key = ?1"
                ),
                [&key],
                read_research_state,
            )
            .optional()?;

        let prev_no_prog = existing
            .as_ref()
            .map_or(0, |s| s.consecutive_no_progress.max(0));
        let (next_no_prog, cooldown_secs) = if made_progress {
            (0, base_cooldown_secs)
        } else {
            let n = prev_no_prog.saturating_add(1);
            let shift = (n.saturating_sub(1)).clamp(0, 6) as u32;
            let cap = max_cooldown_secs.max(base_cooldown_secs);
            let secs = base_cooldown_secs.saturating_mul(1u64 << shift).min(cap);
            (n, secs)
        };
        let cooldown_until_ms = now
            .saturating_add(i64::try_from(cooldown_secs.saturating_mul(1_000)).unwrap_or(i64::MAX));
        let next_daily_count = match existing.as_ref() {
            Some(prev) if prev.daily_date == daily_date => prev.daily_run_count.saturating_add(1),
            _ => 1,
        };
        let next_progress_at = if made_progress {
            Some(now)
        } else {
            existing.as_ref().and_then(|s| s.last_progress_at_ms)
        };
        let next_marker = marker.or_else(|| existing.and_then(|s| s.last_clue_marker));

        tx.execute(
            "INSERT INTO proactive_research_state (
                subject_key, subject_kind, subject_id, consecutive_no_progress,
                cooldown_until_ms, last_checked_at_ms, last_progress_at_ms,
                last_clue_marker, daily_date, daily_run_count, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?6)
             ON CONFLICT(subject_key) DO UPDATE SET
                consecutive_no_progress = excluded.consecutive_no_progress,
                cooldown_until_ms = excluded.cooldown_until_ms,
                last_checked_at_ms = excluded.last_checked_at_ms,
                last_progress_at_ms = excluded.last_progress_at_ms,
                last_clue_marker = excluded.last_clue_marker,
                daily_date = excluded.daily_date,
                daily_run_count = excluded.daily_run_count,
                updated_at_ms = excluded.updated_at_ms",
            params![
                key,
                subject_kind,
                subject_id,
                next_no_prog,
                cooldown_until_ms,
                now,
                next_progress_at,
                next_marker,
                daily_date,
                next_daily_count,
            ],
        )?;

        if increment_global {
            Self::take_daily_budget_in(&tx, daily_date, usize::MAX)?;
        }

        let saved = tx.query_row(
            &format!("SELECT {STATE_COLS} FROM proactive_research_state WHERE subject_key = ?1"),
            [&key],
            read_research_state,
        )?;
        tx.commit()?;
        Ok(saved)
    }

    /// Stage-1 objective timeline persistence for runtime tracking checks WITHOUT bypassing
    /// MainAgent delivery selection. Appends deduplicated timeline updates with `notified = 0`
    /// while deferring `tracking_research_runs` / `outbound_deliveries` to Stage-2 MainAgent.
    pub fn stage_tracking_research_updates(
        &self,
        run_id: &str,
        item_id: &str,
        trigger_kind: &str,
        updates: &[ValidatedProposedTrackedUpdate],
        linked_cron_task_id: Option<&str>,
    ) -> Result<StagedTrackingResearchOutcome> {
        self.stage_tracking_research_updates_with_claim(
            run_id,
            item_id,
            trigger_kind,
            updates,
            linked_cron_task_id,
            None,
        )
    }

    pub(crate) fn stage_tracking_research_updates_with_claim(
        &self,
        run_id: &str,
        item_id: &str,
        trigger_kind: &str,
        updates: &[ValidatedProposedTrackedUpdate],
        linked_cron_task_id: Option<&str>,
        worker_claim: Option<(&str, &str)>,
    ) -> Result<StagedTrackingResearchOutcome> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();

        // A model call can finish after an edit, rebind or lease recovery.
        // Verify ownership before appending anything to the shared timeline.
        if let Some((occurrence_id, token)) = worker_claim {
            let owns_claim: bool = tx.query_row(
                "SELECT EXISTS (
                    SELECT 1 FROM job_occurrences o JOIN scheduled_jobs j ON j.job_id = o.job_id
                    WHERE o.occurrence_id = ?1 AND o.claim_token = ?2 AND o.status = 'running'
                      AND j.version = o.job_version AND j.tracked_item_id = ?3
                      AND j.status = 'active' AND j.enabled = 1
                 )",
                params![occurrence_id, token, item_id],
                |r| r.get(0),
            )?;
            anyhow::ensure!(owns_claim, "scheduled tracking worker lost its claim");
        }

        let insert_abort = |tx: &Transaction<'_>, reason: &str| -> Result<TrackingResearchRun> {
            let aborted = TrackingResearchRun {
                run_id: run_id.to_owned(),
                item_id: item_id.to_owned(),
                trigger_kind: trigger_kind.to_owned(),
                appended_updates: 0,
                decision: "inactive_abort".into(),
                reason: reason.to_owned(),
                summary: String::new(),
                delivery_id: None,
                delivered: false,
                created_at_ms: now,
            };
            tx.execute(
                "INSERT OR IGNORE INTO tracking_research_runs (
                    run_id, item_id, trigger_kind, appended_updates, decision,
                    reason, summary, delivery_id, delivered, created_at_ms
                 ) VALUES (?1, ?2, ?3, 0, 'inactive_abort', ?4, '', NULL, 0, ?5)",
                params![run_id, item_id, trigger_kind, reason, now],
            )?;
            Ok(aborted)
        };

        if let Some(cid) = linked_cron_task_id {
            let job_inactive = tx
                .query_row(
                    "SELECT (status != 'active' OR enabled = 0) FROM scheduled_jobs WHERE job_id = ?1",
                    [cid],
                    |r| r.get::<_, bool>(0),
                )
                .optional()?;
            let cron_cancelled: bool = match job_inactive {
                Some(inactive) => inactive,
                None => tx
                    .query_row(
                        "SELECT status != 'active' FROM scheduled_cron_tasks WHERE task_id = ?1",
                        [cid],
                        |r| r.get(0),
                    )
                    .optional()?
                    .unwrap_or(false),
            };
            if cron_cancelled {
                let run = insert_abort(&tx, "关联定时任务已取消，跳过迟到结果")?;
                tx.commit()?;
                return Ok(StagedTrackingResearchOutcome::InactiveAbort(run));
            }
        }

        let Some((title, status, current_state, origin_channel, origin_chat_id)) = tx
            .query_row(
                "SELECT title, status, current_state, origin_channel, origin_chat_id
                 FROM tracked_items WHERE item_id = ?1",
                [item_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, Option<String>>(3)?,
                        r.get::<_, Option<String>>(4)?,
                    ))
                },
            )
            .optional()?
        else {
            let run = insert_abort(&tx, "写入前复核：跟踪项不存在")?;
            tx.commit()?;
            return Ok(StagedTrackingResearchOutcome::InactiveAbort(run));
        };

        if status != "active" {
            let run = insert_abort(&tx, "写入前复核：跟踪项已结项，丢弃迟到结果")?;
            tx.commit()?;
            return Ok(StagedTrackingResearchOutcome::InactiveAbort(run));
        }

        let paused: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_kv WHERE key = ?1 AND value_json = '1')",
            [format!("cal_tracking_paused:{item_id}")],
            |r| r.get(0),
        )?;
        if paused {
            let run = insert_abort(&tx, "写入前复核：跟踪项处于暂停状态，丢弃迟到结果")?;
            tx.commit()?;
            return Ok(StagedTrackingResearchOutcome::InactiveAbort(run));
        }

        let mut appended = 0usize;
        let mut update_ids = Vec::new();
        for upd in updates {
            let source_kind = clean_non_empty_opt(upd.source_kind.as_deref());
            let source_event_id = clean_non_empty_opt(upd.source_event_id.as_deref());
            if let (Some(sk), Some(seid)) = (&source_kind, &source_event_id) {
                let dup: bool = tx.query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM tracked_item_updates
                        WHERE item_id = ?1 AND source_kind = ?2 AND source_event_id = ?3
                     )",
                    params![item_id, sk, seid],
                    |r| r.get(0),
                )?;
                if dup {
                    continue;
                }
            }
            let update_id = format!("upd_{}", Uuid::now_v7().simple());
            let effective_at = upd.effective_at_ms.unwrap_or(now);
            let next_seq: i64 = tx.query_row(
                "SELECT COALESCE(MAX(seq), 0) + 1 FROM tracked_item_updates WHERE item_id = ?1",
                [item_id],
                |r| r.get(0),
            )?;
            tx.execute(
                "INSERT INTO tracked_item_updates (
                    update_id, item_id, seq, title, current_state, description,
                    effective_at_ms, created_at_ms, source_kind, source_event_id, source_ref, notified
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, 0)",
                params![
                    update_id,
                    item_id,
                    next_seq,
                    upd.title.trim(),
                    upd.current_state.trim(),
                    upd.description.trim(),
                    effective_at,
                    now,
                    source_kind,
                    source_event_id,
                    clean_non_empty_opt(upd.source_ref.as_deref()),
                ],
            )?;
            tx.execute(
                "INSERT INTO tracking_research_updates (run_id, update_id) VALUES (?1, ?2)",
                params![run_id, update_id],
            )?;
            update_ids.push(update_id);
            appended += 1;
        }

        let mut latest_state = current_state;
        if appended > 0 {
            let top_state: String = tx.query_row(
                "SELECT current_state FROM tracked_item_updates
                 WHERE item_id = ?1
                 ORDER BY effective_at_ms DESC, seq DESC LIMIT 1",
                [item_id],
                |r| r.get(0),
            )?;
            tx.execute(
                "UPDATE tracked_items
                 SET current_state = ?2, updated_at_ms = MAX(updated_at_ms + 1, ?3)
                 WHERE item_id = ?1",
                params![item_id, top_state, now],
            )?;
            latest_state = top_state;
        }

        tx.commit()?;
        Ok(StagedTrackingResearchOutcome::Staged {
            appended_updates: appended,
            update_ids,
            current_state: latest_state,
            item_title: title,
            origin_channel: clean_non_empty_opt(origin_channel.as_deref()),
            origin_chat_id: clean_non_empty_opt(origin_chat_id.as_deref()),
        })
    }

    pub(super) fn mark_research_updates_notified(
        tx: &Transaction<'_>,
        run_id: &str,
        item_id: &str,
    ) -> Result<()> {
        tx.execute(
            "UPDATE tracked_item_updates SET notified = 1
             WHERE item_id = ?1 AND update_id IN (
                SELECT update_id FROM tracking_research_updates WHERE run_id = ?2
             )",
            params![item_id, run_id],
        )?;
        Ok(())
    }

    pub fn submit_proactivity_report(
        &self,
        req: &NewProactivityReport,
        enqueue_delivery_wakeup: bool,
        now: i64,
    ) -> Result<ProactivityReportRecord> {
        let target_channel = clean_non_empty_opt(req.target_channel.as_deref());
        let target_chat_id = clean_non_empty_opt(req.target_chat_id.as_deref());
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        if let Some(existing) = tx
            .query_row(
                &format!(
                    "SELECT {PROACT_REPORT_COLS} FROM proactivity_reports WHERE report_id = ?1"
                ),
                [&req.report_id],
                read_proactivity_report,
            )
            .optional()?
        {
            return Ok(existing);
        }

        tx.execute(
            "INSERT INTO proactivity_reports (
                report_id, source_kind, trigger_kind, tracked_item_id, goal_id,
                title, report_markdown, artifacts_json, proposals_json, appended_updates,
                urgent, target_channel, target_chat_id, delivery_status, decision,
                decision_reason, defer_until_ms, defer_condition, delivery_id,
                created_at_ms, decided_at_ms, updated_at_ms
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13, 'pending_selection', NULL,
                '', NULL, NULL, NULL,
                ?14, NULL, ?14
             )",
            params![
                req.report_id,
                req.source_kind,
                req.trigger_kind,
                clean_non_empty_opt(req.tracked_item_id.as_deref()),
                clean_non_empty_opt(req.goal_id.as_deref()),
                req.title,
                req.report_markdown,
                req.artifacts_json,
                req.proposals_json,
                req.appended_updates as i64,
                i64::from(req.urgent),
                target_channel,
                target_chat_id,
                now,
            ],
        )?;

        if enqueue_delivery_wakeup {
            let deliv_ev_id = format!("{PROACTIVITY_DELIVERY_EVENT_PREFIX}{}", req.report_id);
            let prio = if req.urgent {
                PRIORITY_URGENT_HOOK
            } else {
                PRIORITY_WORKER_HANDOFF
            };
            tx.execute(
                "INSERT INTO wakeup_events (
                    event_id, source_kind, priority, channel, chat_id, coalesce_key,
                    respect_quiet, payload_json, status, claim_token, claim_until_ms,
                    attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                 ) VALUES (?1, 'worker_handoff', ?2, ?3, ?4, NULL, 0, ?5, 'pending', NULL, 0, 0, ?6, NULL, ?6, ?6)
                 ON CONFLICT(event_id) DO UPDATE SET
                    status = CASE WHEN wakeup_events.status IN ('done', 'failed') THEN 'pending' ELSE wakeup_events.status END,
                    available_at_ms = excluded.available_at_ms,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    deliv_ev_id,
                    prio,
                    target_channel,
                    target_chat_id,
                    json!({ "report_id": req.report_id }).to_string(),
                    now,
                ],
            )?;
        }

        let saved = tx.query_row(
            &format!("SELECT {PROACT_REPORT_COLS} FROM proactivity_reports WHERE report_id = ?1"),
            [&req.report_id],
            read_proactivity_report,
        )?;
        tx.commit()?;
        if enqueue_delivery_wakeup {
            self.wakeup_notify.notify_waiters();
        }
        Ok(saved)
    }

    pub fn get_proactivity_report(
        &self,
        report_id: &str,
    ) -> Result<Option<ProactivityReportRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!(
                    "SELECT {PROACT_REPORT_COLS} FROM proactivity_reports WHERE report_id = ?1"
                ),
                [report_id],
                read_proactivity_report,
            )
            .optional()?)
    }

    pub fn list_proactivity_reports(
        &self,
        status_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<ProactivityReportRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {PROACT_REPORT_COLS}
             FROM proactivity_reports
             WHERE (?1 IS NULL OR delivery_status = ?1)
             ORDER BY created_at_ms DESC
             LIMIT ?2"
        ))?;
        let rows = stmt.query_map(
            params![status_filter, limit.max(1) as i64],
            read_proactivity_report,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn proactivity_report_defer_until(&self, report_id: &str) -> Result<Option<i64>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT defer_until_ms FROM proactivity_reports
                 WHERE report_id = ?1 AND delivery_status = 'deferred'",
                [report_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten())
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_proactivity_report_notify(
        &self,
        report_id: &str,
        reason: &str,
        channel: Option<String>,
        chat_id: Option<String>,
        active_session_key: Option<&str>,
        messages: Vec<String>,
        enqueue_outbox_wakeup: bool,
        now: i64,
    ) -> Result<Option<String>> {
        if messages.is_empty() {
            self.commit_proactivity_report_skip(report_id, reason, false, now)?;
            return Ok(None);
        }
        let delivery_id = format!("{OUTBOX_PROACTIVITY_PREFIX}{report_id}");
        let joined_summary = messages.join("\n\n");
        let (single_text, multi_messages) = if messages.len() == 1 {
            (messages[0].clone(), Vec::new())
        } else {
            (String::new(), messages)
        };

        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(report) = tx
            .query_row(
                &format!(
                    "SELECT {PROACT_REPORT_COLS} FROM proactivity_reports WHERE report_id = ?1"
                ),
                [report_id],
                read_proactivity_report,
            )
            .optional()?
        else {
            return Ok(None);
        };
        if report.delivery_status == "notified" {
            return Ok(report.delivery_id);
        }
        if matches!(report.delivery_status.as_str(), "skipped" | "aborted") {
            return Ok(None);
        }

        // Gate check if linked to a tracked_item
        if let Some(item_id) = report.tracked_item_id.as_deref() {
            let active: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tracked_items WHERE item_id = ?1 AND status = 'active')",
                [item_id],
                |r| r.get(0),
            )?;
            let paused: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_kv WHERE key = ?1 AND value_json = '1')",
                [format!("cal_tracking_paused:{item_id}")],
                |r| r.get(0),
            )?;
            if !active || paused {
                Self::commit_proactivity_report_skip_in(
                    &tx,
                    report_id,
                    "tracked item became inactive or paused before delivery",
                    true,
                    now,
                )?;
                tx.commit()?;
                return Ok(None);
            }
        }

        let clean_channel = clean_non_empty_opt(channel.as_deref());
        let clean_chat_id = clean_non_empty_opt(chat_id.as_deref());
        let reply = StoredChatReply {
            channel: clean_channel.clone(),
            chat_id: clean_chat_id.clone(),
            text: single_text,
            messages: multi_messages,
            tracked_item_id: report.tracked_item_id.clone(),
            briefing: None,
            reschedule_prompt: false,
            stopped_calendar_update: None,
        };
        let outbox = OutboundDeliveryRecord {
            delivery_id: delivery_id.clone(),
            kind: "chat_reply".into(),
            payload_json: serde_json::to_string(&reply)?,
            status: "pending".into(),
            created_at_ms: now,
            updated_at_ms: now,
        };
        insert_delivery(&tx, &outbox, true)?;

        if let Some(sess_key) = active_session_key.filter(|s| !s.is_empty()) {
            let msg_id = format!("proact_msg_{report_id}");
            tx.execute(
                "INSERT OR IGNORE INTO chat_messages (
                    id, session_key, role, content_json, reasoning, tool_calls_json, created_at_ms
                 ) VALUES (?1, ?2, 'background_summary', ?3, NULL, NULL, ?4)",
                params![
                    msg_id,
                    sess_key,
                    json!({ "text": joined_summary }).to_string(),
                    now,
                ],
            )?;
        }

        tx.execute(
            "UPDATE proactivity_reports
             SET delivery_status = 'notified',
                 decision = 'notify',
                 decision_reason = ?2,
                 target_channel = COALESCE(?3, target_channel),
                 target_chat_id = COALESCE(?4, target_chat_id),
                 defer_until_ms = NULL,
                 defer_condition = NULL,
                 delivery_id = ?5,
                 decided_at_ms = ?6,
                 updated_at_ms = ?6
             WHERE report_id = ?1",
            params![
                report_id,
                reason,
                clean_channel,
                clean_chat_id,
                delivery_id,
                now
            ],
        )?;

        if let Some(item_id) = report.tracked_item_id.as_deref() {
            Self::mark_research_updates_notified(&tx, report_id, item_id)?;
            tx.execute(
                "INSERT OR IGNORE INTO tracking_research_runs (
                    run_id, item_id, trigger_kind, appended_updates, decision,
                    reason, summary, delivery_id, delivered, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'notify', ?5, ?6, ?7, 0, ?8)",
                params![
                    report_id,
                    item_id,
                    report.trigger_kind,
                    report.appended_updates as i64,
                    reason,
                    joined_summary,
                    delivery_id,
                    now,
                ],
            )?;
        }

        if enqueue_outbox_wakeup {
            let outbox_ev = NewWakeupEvent::outbox_delivery(&delivery_id, Some(0));
            tx.execute(
                "INSERT INTO wakeup_events (
                    event_id, source_kind, priority, channel, chat_id, coalesce_key,
                    respect_quiet, payload_json, status, claim_token, claim_until_ms,
                    attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                 ) VALUES (?1, 'outbox_delivery', ?2, NULL, NULL, NULL, 0, ?3, 'pending', NULL, 0, 0, 0, NULL, ?4, ?4)
                 ON CONFLICT(event_id) DO UPDATE SET
                    status = 'pending',
                    claim_token = NULL,
                    claim_until_ms = 0,
                    available_at_ms = 0,
                    updated_at_ms = excluded.updated_at_ms",
                params![
                    outbox_ev.event_id,
                    PRIORITY_OUTBOX,
                    outbox_ev.payload_json,
                    now,
                ],
            )?;
        }

        tx.commit()?;
        if enqueue_outbox_wakeup {
            self.wakeup_notify.notify_waiters();
        }
        Ok(Some(delivery_id))
    }

    pub fn commit_proactivity_report_defer(
        &self,
        report_id: &str,
        reason: &str,
        defer_until_ms: i64,
        defer_condition: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE proactivity_reports
             SET delivery_status = 'deferred',
                 decision = 'defer',
                 decision_reason = ?2,
                 defer_until_ms = ?3,
                 defer_condition = ?4,
                 decided_at_ms = ?5,
                 updated_at_ms = ?5
             WHERE report_id = ?1 AND delivery_status IN ('pending_selection', 'deferred')",
            params![report_id, reason, defer_until_ms, defer_condition, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn commit_proactivity_report_skip(
        &self,
        report_id: &str,
        reason: &str,
        aborted: bool,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::commit_proactivity_report_skip_in(&tx, report_id, reason, aborted, now)?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn commit_proactivity_report_skip_in(
        tx: &rusqlite::Transaction<'_>,
        report_id: &str,
        reason: &str,
        aborted: bool,
        now: i64,
    ) -> Result<()> {
        let Some(report) = tx
            .query_row(
                &format!(
                    "SELECT {PROACT_REPORT_COLS} FROM proactivity_reports WHERE report_id = ?1"
                ),
                [report_id],
                read_proactivity_report,
            )
            .optional()?
        else {
            return Ok(());
        };
        if matches!(
            report.delivery_status.as_str(),
            "notified" | "skipped" | "aborted"
        ) {
            return Ok(());
        }
        let status = if aborted { "aborted" } else { "skipped" };
        tx.execute(
            "UPDATE proactivity_reports
             SET delivery_status = ?2,
                 decision = 'skip',
                 decision_reason = ?3,
                 defer_until_ms = NULL,
                 defer_condition = NULL,
                 decided_at_ms = ?4,
                 updated_at_ms = ?4
             WHERE report_id = ?1",
            params![report_id, status, reason, now],
        )?;

        if let Some(item_id) = report.tracked_item_id.as_deref() {
            let run_decision = if aborted { "inactive_abort" } else { "skip" };
            tx.execute(
                "INSERT OR IGNORE INTO tracking_research_runs (
                    run_id, item_id, trigger_kind, appended_updates, decision,
                    reason, summary, delivery_id, delivered, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 0, ?8)",
                params![
                    report_id,
                    item_id,
                    report.trigger_kind,
                    report.appended_updates as i64,
                    run_decision,
                    reason,
                    report.report_markdown,
                    now,
                ],
            )?;
        }
        Ok(())
    }

    pub(crate) fn briefing_reports(&self, chat_id: Option<&str>) -> Result<Vec<BriefingReport>> {
        Self::briefing_reports_in(&self.lock(), chat_id)
    }

    fn briefing_reports_in(
        conn: &rusqlite::Connection,
        chat_id: Option<&str>,
    ) -> Result<Vec<BriefingReport>> {
        let mut stmt = conn.prepare(
            "WITH candidates AS (
                SELECT 0 AS scheduled, report_id AS id, title, report_markdown, tracked_item_id,
                       target_channel, target_chat_id, created_at_ms, updated_at_ms
                FROM proactivity_reports
                WHERE delivery_status = 'deferred' AND defer_condition = 'next_briefing'
                UNION ALL
                SELECT 1, r.occurrence_id, j.title, r.report_markdown, j.tracked_item_id,
                       j.target_channel, j.target_chat_id, r.created_at_ms, r.updated_at_ms
                FROM job_worker_reports r JOIN scheduled_jobs j ON j.job_id = r.job_id
                WHERE r.delivery_status = 'deferred' AND r.defer_condition = 'next_briefing'
                  AND j.enabled = 1 AND j.status = 'active' AND j.version = r.job_version
             )
             SELECT scheduled, id, title, report_markdown, updated_at_ms, created_at_ms FROM candidates AS c
             WHERE (target_channel IS NULL OR target_channel = 'telegram')
               AND (target_chat_id IS NULL OR target_chat_id = ?1)
               AND (tracked_item_id IS NULL OR (
                    EXISTS (SELECT 1 FROM tracked_items WHERE item_id = c.tracked_item_id AND status = 'active')
                    AND NOT EXISTS (SELECT 1 FROM runtime_kv WHERE key = 'cal_tracking_paused:' || c.tracked_item_id AND value_json = '1')
               ))
             ORDER BY created_at_ms, scheduled, id",
        )?;
        let rows = stmt.query_map([chat_id], |r| {
            Ok(BriefingReport {
                scheduled: r.get(0)?,
                id: r.get(1)?,
                title: r.get(2)?,
                markdown: r.get(3)?,
                updated_at_ms: r.get(4)?,
                created_at_ms: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub(super) fn fold_briefing_reports(
        tx: &Transaction<'_>,
        chat_id: Option<&str>,
        snapshot: &[BriefingReport],
    ) -> Result<()> {
        if snapshot.is_empty() {
            return Ok(());
        }
        // The model ran outside the transaction. If any input became stale,
        // roll back the outbox insert and let the next tick regenerate it.
        let current: std::collections::HashSet<_> = Self::briefing_reports_in(tx, chat_id)?
            .into_iter()
            .collect();
        let now = now_ms();
        for report in snapshot {
            anyhow::ensure!(
                current.contains(report),
                "deferred report changed during briefing"
            );
            let reason = "folded_into_briefing";
            let prefix = if report.scheduled {
                Self::commit_scheduled_report_skip_in(tx, &report.id, reason, false, now)?;
                super::JOB_DELIVERY_EVENT_PREFIX
            } else {
                Self::commit_proactivity_report_skip_in(tx, &report.id, reason, false, now)?;
                PROACTIVITY_DELIVERY_EVENT_PREFIX
            };
            tx.execute(
                "UPDATE wakeup_events SET status = 'done', updated_at_ms = ?2
                 WHERE event_id = ?1 AND status = 'pending'",
                params![format!("{prefix}{}", report.id), now],
            )?;
        }
        Ok(())
    }

    /// Resolves a private fallback destination chat ID from historical authorized interactions,
    /// active chat sessions, or redeemed Telegram pairing records when `default_chat_id` is empty `""`.
    pub fn resolve_fallback_chat_id(&self, channel: &str) -> Result<Option<String>> {
        let ch = channel.trim();
        if ch.is_empty() {
            return Ok(None);
        }
        let conn = self.lock();
        if ch == "telegram" {
            // 1. Most recent private inbound message/command (private Telegram chat IDs never start with '-')
            if let Some(cid) = conn
                .query_row(
                    "SELECT chat_id FROM inbound_updates
                     WHERE channel = 'telegram'
                       AND kind IN ('message', 'private_command')
                       AND TRIM(chat_id) != ''
                       AND chat_id NOT LIKE '-%'
                     ORDER BY created_at_ms DESC, update_id DESC
                     LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                let trimmed = cid.trim();
                if !trimmed.is_empty() {
                    return Ok(Some(trimmed.to_owned()));
                }
            }
        } else if let Some(cid) = conn
            .query_row(
                "SELECT chat_id FROM inbound_updates
                 WHERE channel = ?1 AND TRIM(chat_id) != ''
                 ORDER BY created_at_ms DESC, update_id DESC
                 LIMIT 1",
                [ch],
                |r| r.get::<_, String>(0),
            )
            .optional()?
        {
            let trimmed = cid.trim();
            if !trimmed.is_empty() {
                return Ok(Some(trimmed.to_owned()));
            }
        }

        // 2. Most recently active chat_sessions for `<channel>:<chat_id>`
        let prefix = format!("{ch}:");
        let like_pat = format!("{prefix}%");
        {
            let mut stmt = conn.prepare(
                "SELECT logical_session_key FROM chat_sessions
                 WHERE logical_session_key LIKE ?1
                 ORDER BY updated_at_ms DESC
                 LIMIT 10",
            )?;
            let rows = stmt.query_map([like_pat], |r| r.get::<_, String>(0))?;
            for key in rows {
                let key = key?;
                if let Some(rest) = key.strip_prefix(&prefix) {
                    let cid = rest.trim();
                    if !cid.is_empty() && !(ch == "telegram" && cid.starts_with('-')) {
                        return Ok(Some(cid.to_owned()));
                    }
                }
            }
        }

        // 3. Telegram pairing record fallback (private chat_id == positive user_id)
        if ch == "telegram" {
            if let Some(cid) = conn
                .query_row(
                    "SELECT chat_id FROM inbound_updates
                     WHERE channel = 'telegram'
                       AND kind = 'private_pair'
                       AND TRIM(chat_id) != ''
                       AND chat_id NOT LIKE '-%'
                     ORDER BY created_at_ms DESC, update_id DESC
                     LIMIT 1",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                let trimmed = cid.trim();
                if !trimmed.is_empty() {
                    return Ok(Some(trimmed.to_owned()));
                }
            }
            if let Some(uid) = conn
                .query_row(
                    "SELECT user_id FROM telegram_pairing_codes
                     WHERE user_id > 0
                     ORDER BY expires_at_ms DESC
                     LIMIT 1",
                    [],
                    |r| r.get::<_, i64>(0),
                )
                .optional()?
            {
                return Ok(Some(uid.to_string()));
            }
        }

        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn research_attempt_budget_is_shared_across_connections_and_resets_daily() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let db = tmp.path().join("agent.db");
        let a = Store::open(&db)?;
        let b = Store::open(&db)?;
        assert!(a.take_research_budget("2026-12-11", 1)?);
        assert!(!b.take_research_budget("2026-12-11", 1)?);
        assert!(b.take_research_budget("2026-12-12", 1)?);
        assert_eq!(a.global_proactive_research_runs_on_date("2026-12-12")?, 1);
        Ok(())
    }
}
