use anyhow::{Result, bail, ensure};
use rusqlite::{OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::{Store, now_ms};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledCronTaskRecord {
    pub task_id: String,
    pub title: String,
    pub cron_expr: String,
    pub timezone: String,
    pub prompt: String,
    pub target_channel: Option<String>,
    pub target_chat_id: Option<String>,
    pub tracked_item_id: Option<String>,
    pub status: String,
    pub cancel_reason: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedItemRecord {
    pub item_id: String,
    pub title: String,
    pub background: String,
    pub status: String,
    pub status_reason: Option<String>,
    pub current_state: String,
    pub cal_event_id: Option<String>,
    pub cal_todo_id: Option<String>,
    pub refs: Vec<String>,
    pub origin_channel: Option<String>,
    pub origin_chat_id: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedItemUpdateRecord {
    pub update_id: String,
    pub item_id: String,
    pub seq: i64,
    pub title: String,
    pub current_state: String,
    pub description: String,
    pub effective_at_ms: i64,
    pub created_at_ms: i64,
    pub source_kind: Option<String>,
    pub source_event_id: Option<String>,
    pub source_ref: Option<String>,
    pub notified: bool,
}

#[derive(Debug, Clone)]
pub struct NewTrackedItem {
    pub item_id: String,
    pub title: String,
    pub background: String,
    pub initial_state: String,
    pub initial_update_title: Option<String>,
    pub initial_description: Option<String>,
    pub effective_at_ms: Option<i64>,
    pub cal_event_id: Option<String>,
    pub cal_todo_id: Option<String>,
    pub refs: Vec<String>,
    pub origin_channel: Option<String>,
    pub origin_chat_id: Option<String>,
    pub source_kind: Option<String>,
    pub source_event_id: Option<String>,
    pub source_ref: Option<String>,
}

#[derive(Debug, Clone)]
pub struct NewTrackedItemUpdate {
    pub update_id: Option<String>,
    pub item_id: String,
    pub title: String,
    pub current_state: String,
    pub description: String,
    pub effective_at_ms: Option<i64>,
    pub source_kind: Option<String>,
    pub source_event_id: Option<String>,
    pub source_ref: Option<String>,
    pub notified: bool,
    pub require_active: bool,
}

#[derive(Debug, Clone)]
pub enum AppendTrackedUpdateOutcome {
    Appended {
        item: TrackedItemRecord,
        update: TrackedItemUpdateRecord,
    },
    Deduplicated {
        item: TrackedItemRecord,
        existing: TrackedItemUpdateRecord,
    },
    InactiveItem {
        item: TrackedItemRecord,
    },
}

#[derive(Debug, Clone)]
pub struct ValidatedProposedTrackedUpdate {
    pub title: String,
    pub current_state: String,
    pub description: String,
    pub effective_at_ms: Option<i64>,
    pub source_kind: Option<String>,
    pub source_event_id: Option<String>,
    pub source_ref: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedItemSubscription {
    pub sub_id: String,
    pub item_id: String,
    pub kind: String,
    pub target_name: String,
    pub source_filter: Option<String>,
    pub conversation_filter: Option<String>,
    pub keywords: Vec<String>,
    pub active: bool,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackingResearchRun {
    pub run_id: String,
    pub item_id: String,
    pub trigger_kind: String,
    pub appended_updates: usize,
    pub decision: String,
    pub reason: String,
    pub summary: String,
    pub delivery_id: Option<String>,
    pub delivered: bool,
    pub created_at_ms: i64,
}

const CRON_COLS: &str = "task_id, title, cron_expr, timezone, prompt, target_channel,
    target_chat_id, tracked_item_id, status, cancel_reason, created_at_ms, updated_at_ms";

const ITEM_COLS: &str = "item_id, title, background, status, status_reason, current_state,
    cal_event_id, cal_todo_id, refs_json, origin_channel, origin_chat_id, created_at_ms, updated_at_ms";

const UPDATE_COLS: &str = "update_id, item_id, seq, title, current_state, description,
    effective_at_ms, created_at_ms, source_kind, source_event_id, source_ref, notified";

const SUB_COLS: &str = "sub_id, item_id, kind, target_name, source_filter, conversation_filter,
    keywords_json, active, created_at_ms, updated_at_ms";

fn read_cron_task(row: &Row<'_>) -> rusqlite::Result<ScheduledCronTaskRecord> {
    Ok(ScheduledCronTaskRecord {
        task_id: row.get(0)?,
        title: row.get(1)?,
        cron_expr: row.get(2)?,
        timezone: row.get(3)?,
        prompt: row.get(4)?,
        target_channel: row.get(5)?,
        target_chat_id: row.get(6)?,
        tracked_item_id: row.get(7)?,
        status: row.get(8)?,
        cancel_reason: row.get(9)?,
        created_at_ms: row.get(10)?,
        updated_at_ms: row.get(11)?,
    })
}

fn read_tracked_item(row: &Row<'_>) -> rusqlite::Result<TrackedItemRecord> {
    let refs_raw: String = row.get(8)?;
    let refs: Vec<String> = serde_json::from_str(&refs_raw).unwrap_or_default();
    Ok(TrackedItemRecord {
        item_id: row.get(0)?,
        title: row.get(1)?,
        background: row.get(2)?,
        status: row.get(3)?,
        status_reason: row.get(4)?,
        current_state: row.get(5)?,
        cal_event_id: row.get(6)?,
        cal_todo_id: row.get(7)?,
        refs,
        origin_channel: row.get(9)?,
        origin_chat_id: row.get(10)?,
        created_at_ms: row.get(11)?,
        updated_at_ms: row.get(12)?,
    })
}

fn read_tracked_update(row: &Row<'_>) -> rusqlite::Result<TrackedItemUpdateRecord> {
    Ok(TrackedItemUpdateRecord {
        update_id: row.get(0)?,
        item_id: row.get(1)?,
        seq: row.get(2)?,
        title: row.get(3)?,
        current_state: row.get(4)?,
        description: row.get(5)?,
        effective_at_ms: row.get(6)?,
        created_at_ms: row.get(7)?,
        source_kind: row.get(8)?,
        source_event_id: row.get(9)?,
        source_ref: row.get(10)?,
        notified: row.get::<_, i64>(11)? != 0,
    })
}

fn read_subscription(row: &Row<'_>) -> rusqlite::Result<TrackedItemSubscription> {
    let kw_raw: String = row.get(6)?;
    let keywords: Vec<String> = serde_json::from_str(&kw_raw).unwrap_or_default();
    Ok(TrackedItemSubscription {
        sub_id: row.get(0)?,
        item_id: row.get(1)?,
        kind: row.get(2)?,
        target_name: row.get(3)?,
        source_filter: row.get(4)?,
        conversation_filter: row.get(5)?,
        keywords,
        active: row.get::<_, i64>(7)? != 0,
        created_at_ms: row.get(8)?,
        updated_at_ms: row.get(9)?,
    })
}

impl Store {
    // ---- Scheduled Cron Tasks ----

    pub fn insert_scheduled_cron_task(
        &self,
        task: &ScheduledCronTaskRecord,
    ) -> Result<ScheduledCronTaskRecord> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let saved = Self::insert_scheduled_cron_task_in(&tx, task)?;
        tx.commit()?;
        Ok(saved)
    }

    fn insert_scheduled_cron_task_in(
        tx: &rusqlite::Transaction<'_>,
        task: &ScheduledCronTaskRecord,
    ) -> Result<ScheduledCronTaskRecord> {
        if let Some(existing) = tx
            .query_row(
                &format!("SELECT {CRON_COLS} FROM scheduled_cron_tasks WHERE task_id = ?1"),
                [&task.task_id],
                read_cron_task,
            )
            .optional()?
        {
            let identical = existing.status == "active"
                && existing.cron_expr == task.cron_expr
                && existing.timezone == task.timezone
                && existing.prompt == task.prompt
                && existing.target_channel == task.target_channel
                && existing.target_chat_id == task.target_chat_id
                && existing.tracked_item_id == task.tracked_item_id;
            if identical {
                return Ok(existing);
            }
            bail!(
                "cron task `{}` already exists with different parameters or status `{}`",
                task.task_id,
                existing.status
            );
        }
        if let Some((sj_status, sj_kind)) = tx
            .query_row(
                "SELECT status, schedule_kind FROM scheduled_jobs WHERE job_id = ?1",
                [&task.task_id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()?
        {
            bail!(
                "scheduled job `{}` already exists (kind `{sj_kind}`, status `{sj_status}`)",
                task.task_id
            );
        }
        if let Some(item_id) = task.tracked_item_id.as_deref().filter(|s| !s.is_empty()) {
            let item_active: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tracked_items WHERE item_id = ?1 AND status = 'active')",
                [item_id],
                |r| r.get(0),
            )?;
            ensure!(
                item_active,
                "tracked_item_id `{item_id}` does not exist or is already completed"
            );
        }
        tx.execute(
            "INSERT INTO scheduled_cron_tasks (
                task_id, title, cron_expr, timezone, prompt, target_channel,
                target_chat_id, tracked_item_id, status, cancel_reason, created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                task.task_id,
                task.title,
                task.cron_expr,
                task.timezone,
                task.prompt,
                task.target_channel,
                task.target_chat_id,
                task.tracked_item_id,
                task.status,
                task.cancel_reason,
                task.created_at_ms,
                task.updated_at_ms,
            ],
        )?;
        tx.execute(
            "INSERT INTO scheduled_jobs (
                job_id, version, title, body, owner, schedule_kind, schedule_expr,
                timezone_ref, timing_mode, window_mins, prep_lead_mins, missed_policy,
                grace_mins, target_channel, target_chat_id, tracked_item_id, enabled,
                status, status_reason, timeout_secs, max_retries, next_planned_at_ms,
                next_worker_at_ms, next_deliver_at_ms, next_resolved_tz, created_at_ms, updated_at_ms
            ) VALUES (
                ?1, 1, ?2, ?3, 'user', 'cron', ?4,
                ?5, 'exact', 0, 0, 'skip',
                60, ?6, ?7, ?8, ?9,
                ?10, ?11, 180, 3, NULL,
                NULL, NULL, ?5, ?12, ?13
            )",
            params![
                task.task_id,
                task.title,
                task.prompt,
                task.cron_expr,
                task.timezone,
                task.target_channel,
                task.target_chat_id,
                task.tracked_item_id,
                i64::from(task.status == "active"),
                task.status,
                task.cancel_reason,
                task.created_at_ms,
                task.updated_at_ms,
            ],
        )?;
        if let Some(item_id) = task.tracked_item_id.as_deref().filter(|s| !s.is_empty()) {
            let sub_id = format!("sub_cron_{item_id}_{}", task.task_id);
            tx.execute(
                "INSERT OR REPLACE INTO tracked_item_subscriptions (
                    sub_id, item_id, kind, target_name, source_filter, conversation_filter,
                    keywords_json, active, created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, 'cron', ?3, NULL, NULL, '[]', 1, ?4, ?4)",
                params![sub_id, item_id, task.task_id, task.created_at_ms],
            )?;
        }
        let saved = tx.query_row(
            &format!("SELECT {CRON_COLS} FROM scheduled_cron_tasks WHERE task_id = ?1"),
            [&task.task_id],
            read_cron_task,
        )?;
        Ok(saved)
    }

    pub fn get_scheduled_cron_task(
        &self,
        task_id: &str,
    ) -> Result<Option<ScheduledCronTaskRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {CRON_COLS} FROM scheduled_cron_tasks WHERE task_id = ?1"),
                [task_id],
                read_cron_task,
            )
            .optional()?)
    }

    pub fn list_scheduled_cron_tasks(
        &self,
        include_cancelled: bool,
        tracked_item_id: Option<&str>,
    ) -> Result<Vec<ScheduledCronTaskRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {CRON_COLS} FROM scheduled_cron_tasks
             WHERE (?1 = 1 OR status = 'active')
               AND (?2 IS NULL OR tracked_item_id = ?2)
             ORDER BY created_at_ms ASC"
        ))?;
        let rows = stmt.query_map(
            params![i64::from(include_cancelled), tracked_item_id],
            read_cron_task,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn link_cron_task_to_tracked_item(
        &self,
        task_id: &str,
        item_id: &str,
    ) -> Result<ScheduledCronTaskRecord> {
        let (task, _) = self.bind_existing_cron_task_to_tracked_item(task_id, item_id, &[])?;
        Ok(task)
    }

    pub fn bind_existing_cron_task_to_tracked_item(
        &self,
        task_id: &str,
        item_id: &str,
        keywords: &[String],
    ) -> Result<(ScheduledCronTaskRecord, TrackedItemSubscription)> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let item_active: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM tracked_items WHERE item_id = ?1 AND status = 'active')",
            [item_id],
            |r| r.get(0),
        )?;
        ensure!(
            item_active,
            "cannot bind subscription to missing or completed tracked item `{item_id}`"
        );
        let existing_cron = tx
            .query_row(
                &format!("SELECT {CRON_COLS} FROM scheduled_cron_tasks WHERE task_id = ?1"),
                [task_id],
                read_cron_task,
            )
            .optional()?;
        let sj_row = tx
            .query_row(
                "SELECT title, schedule_expr, COALESCE(next_resolved_tz, timezone_ref), body,
                        target_channel, target_chat_id, status, status_reason, created_at_ms
                 FROM scheduled_jobs WHERE job_id = ?1",
                [task_id],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, Option<String>>(4)?,
                        r.get::<_, Option<String>>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, Option<String>>(7)?,
                        r.get::<_, i64>(8)?,
                    ))
                },
            )
            .optional()?;
        match (&existing_cron, &sj_row) {
            (_, Some((_, _, _, _, _, _, status, _, _))) => {
                ensure!(
                    status != "cancelled",
                    "scheduled job `{task_id}` is already cancelled"
                );
            }
            (Some(existing), None) => {
                ensure!(
                    existing.status == "active",
                    "scheduled cron task `{task_id}` is already cancelled"
                );
            }
            (None, None) => {
                bail!("scheduled cron task `{task_id}` not found");
            }
        }
        let now = now_ms();
        let kw_json = serde_json::to_string(keywords)?;
        // Deactivate any prior cron subscription on another item before transferring ownership.
        tx.execute(
            "UPDATE tracked_item_subscriptions
             SET active = 0, updated_at_ms = ?3
             WHERE kind = 'cron' AND target_name = ?1 AND item_id != ?2",
            params![task_id, item_id, now],
        )?;
        tx.execute(
            "UPDATE scheduled_cron_tasks
             SET tracked_item_id = ?2, updated_at_ms = ?3
             WHERE task_id = ?1",
            params![task_id, item_id, now],
        )?;
        tx.execute(
            "UPDATE scheduled_jobs
             SET tracked_item_id = ?2, updated_at_ms = ?3
             WHERE job_id = ?1",
            params![task_id, item_id, now],
        )?;
        let sub_id = format!("sub_cron_{item_id}_{task_id}");
        tx.execute(
            "INSERT INTO tracked_item_subscriptions (
                sub_id, item_id, kind, target_name, source_filter, conversation_filter,
                keywords_json, active, created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, 'cron', ?3, NULL, NULL, ?4, 1, ?5, ?5)
             ON CONFLICT(sub_id) DO UPDATE SET
                keywords_json = excluded.keywords_json,
                active = 1,
                updated_at_ms = excluded.updated_at_ms",
            params![sub_id, item_id, task_id, kw_json, now],
        )?;
        let saved = match tx
            .query_row(
                &format!("SELECT {CRON_COLS} FROM scheduled_cron_tasks WHERE task_id = ?1"),
                [task_id],
                read_cron_task,
            )
            .optional()?
        {
            Some(row) => row,
            None => {
                let (title, expr, tz, prompt, ch, cid, status, reason, created_at_ms) =
                    sj_row.expect("checked sj_row");
                ScheduledCronTaskRecord {
                    task_id: task_id.to_owned(),
                    title,
                    cron_expr: expr,
                    timezone: tz,
                    prompt,
                    target_channel: ch,
                    target_chat_id: cid,
                    tracked_item_id: Some(item_id.to_owned()),
                    status,
                    cancel_reason: reason,
                    created_at_ms,
                    updated_at_ms: now,
                }
            }
        };
        let sub = tx.query_row(
            &format!("SELECT {SUB_COLS} FROM tracked_item_subscriptions WHERE sub_id = ?1"),
            [&sub_id],
            read_subscription,
        )?;
        tx.commit()?;
        Ok((saved, sub))
    }

    pub fn cancel_scheduled_cron_task(
        &self,
        task_id: &str,
        reason: Option<&str>,
    ) -> Result<Option<ScheduledCronTaskRecord>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let changed = tx.execute(
            "UPDATE scheduled_cron_tasks
             SET status = 'cancelled',
                 cancel_reason = COALESCE(?2, cancel_reason),
                 updated_at_ms = ?3
             WHERE task_id = ?1 AND status = 'active'",
            params![task_id, reason, now],
        )?;
        let sj_changed = tx.execute(
            "UPDATE scheduled_jobs
             SET version = version + 1, enabled = 0, status = 'cancelled',
                 status_reason = COALESCE(?2, status_reason),
                 next_planned_at_ms = NULL, next_worker_at_ms = NULL, next_deliver_at_ms = NULL,
                 updated_at_ms = ?3
             WHERE job_id = ?1 AND status != 'cancelled'",
            params![task_id, reason, now],
        )?;
        if changed > 0 || sj_changed > 0 {
            let prefix_lo = format!("cron:{task_id}:");
            let prefix_hi = format!("cron:{task_id};");
            tx.execute(
                "UPDATE wakeup_events
                 SET status = 'done', updated_at_ms = ?3
                 WHERE status = 'pending' AND event_id >= ?1 AND event_id < ?2",
                params![prefix_lo, prefix_hi, now],
            )?;
            tx.execute(
                "UPDATE job_worker_reports
                 SET delivery_status = 'aborted',
                     decision = 'skip',
                     decision_reason = COALESCE(?2, 'job cancelled'),
                     defer_until_ms = NULL,
                     defer_condition = NULL,
                     decided_at_ms = ?3,
                     updated_at_ms = ?3
                 WHERE job_id = ?1 AND delivery_status IN ('pending_selection', 'deferred')",
                params![task_id, reason, now],
            )?;
            tx.execute(
                "UPDATE job_occurrences
                 SET status = 'cancelled', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
                 WHERE job_id = ?1 AND status IN ('queued', 'running', 'report_ready')",
                params![task_id, now],
            )?;
            let jw_lo = format!("job_worker:occ:{task_id}:");
            let jw_hi = format!("job_worker:occ:{task_id};");
            let jd_lo = format!("job_delivery:occ:{task_id}:");
            let jd_hi = format!("job_delivery:occ:{task_id};");
            tx.execute(
                "UPDATE wakeup_events
                 SET status = 'done', updated_at_ms = ?5
                 WHERE status = 'pending'
                   AND ((event_id >= ?1 AND event_id < ?2) OR (event_id >= ?3 AND event_id < ?4))",
                params![jw_lo, jw_hi, jd_lo, jd_hi, now],
            )?;
            tx.execute(
                "UPDATE tracked_item_subscriptions
                 SET active = 0, updated_at_ms = ?2
                 WHERE kind = 'cron' AND target_name = ?1",
                params![task_id, now],
            )?;
        }
        let record = tx
            .query_row(
                &format!("SELECT {CRON_COLS} FROM scheduled_cron_tasks WHERE task_id = ?1"),
                [task_id],
                read_cron_task,
            )
            .optional()?;
        tx.commit()?;
        Ok(record)
    }

    // ---- Tracked Items & Append-Only Updates ----

    pub fn create_tracked_item(
        &self,
        req: &NewTrackedItem,
    ) -> Result<(TrackedItemRecord, Option<TrackedItemUpdateRecord>)> {
        self.create_tracked_item_with_schedule(req, true, None)
    }

    pub(crate) fn create_tracked_item_with_schedule(
        &self,
        req: &NewTrackedItem,
        enroll: bool,
        schedule: Option<&ScheduledCronTaskRecord>,
    ) -> Result<(TrackedItemRecord, Option<TrackedItemUpdateRecord>)> {
        validate_tracked_item_id(req.item_id.trim())?;
        ensure!(
            !req.title.trim().is_empty(),
            "tracked item title must not be empty"
        );
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let created = Self::create_tracked_item_in(&tx, req, enroll)?;
        if let Some(task) = schedule {
            Self::insert_scheduled_cron_task_in(&tx, task)?;
        }
        tx.commit()?;
        Ok(created)
    }

    fn create_tracked_item_in(
        tx: &rusqlite::Transaction<'_>,
        req: &NewTrackedItem,
        enroll: bool,
    ) -> Result<(TrackedItemRecord, Option<TrackedItemUpdateRecord>)> {
        if let Some(existing) = tx
            .query_row(
                &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
                [&req.item_id],
                read_tracked_item,
            )
            .optional()?
        {
            let identical = existing.status == "active"
                && existing.title == req.title.trim()
                && existing.origin_channel == req.origin_channel
                && existing.origin_chat_id == req.origin_chat_id;
            if !identical {
                bail!(
                    "tracked item `{}` already exists with different parameters or status `{}`",
                    req.item_id,
                    existing.status
                );
            }
            let latest = tx
                .query_row(
                    &format!(
                        "SELECT {UPDATE_COLS} FROM tracked_item_updates
                         WHERE item_id = ?1
                         ORDER BY effective_at_ms DESC, seq DESC LIMIT 1"
                    ),
                    [&req.item_id],
                    read_tracked_update,
                )
                .optional()?;
            return Ok((existing, latest));
        }

        let now = now_ms();
        let effective_at = req.effective_at_ms.unwrap_or(now);
        let initial_state = req.initial_state.trim();
        let refs_json = serde_json::to_string(&req.refs)?;
        tx.execute(
            "INSERT INTO tracked_items (
                item_id, title, background, status, status_reason, current_state,
                cal_event_id, cal_todo_id, refs_json, origin_channel, origin_chat_id,
                created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, 'active', NULL, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)",
            params![
                req.item_id,
                req.title.trim(),
                req.background.trim(),
                initial_state,
                req.cal_event_id,
                req.cal_todo_id,
                refs_json,
                req.origin_channel,
                req.origin_chat_id,
                now,
            ],
        )?;

        let first_update = if !initial_state.is_empty() {
            let update_id = format!("upd_{}", Uuid::now_v7().simple());
            let upd_title = req
                .initial_update_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("建项初始状态");
            let desc = req
                .initial_description
                .as_deref()
                .unwrap_or(&req.background)
                .trim();
            tx.execute(
                "INSERT INTO tracked_item_updates (
                    update_id, item_id, seq, title, current_state, description,
                    effective_at_ms, created_at_ms, source_kind, source_event_id, source_ref, notified
                ) VALUES (?1, ?2, 1, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0)",
                params![
                    update_id,
                    req.item_id,
                    upd_title,
                    initial_state,
                    desc,
                    effective_at,
                    now,
                    req.source_kind,
                    req.source_event_id,
                    req.source_ref,
                ],
            )?;
            Some(tx.query_row(
                &format!("SELECT {UPDATE_COLS} FROM tracked_item_updates WHERE update_id = ?1"),
                [&update_id],
                read_tracked_update,
            )?)
        } else {
            None
        };

        let item = tx.query_row(
            &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
            [&req.item_id],
            read_tracked_item,
        )?;
        if enroll {
            super::proactivity::enroll_proactive_research_in_tx(
                tx,
                "tracked_item",
                &req.item_id,
                now,
            )?;
        }
        Ok((item, first_update))
    }

    pub fn append_tracked_item_update(
        &self,
        req: &NewTrackedItemUpdate,
    ) -> Result<AppendTrackedUpdateOutcome> {
        ensure!(
            !req.current_state.trim().is_empty(),
            "tracked update current_state must not be empty"
        );
        ensure!(
            !req.title.trim().is_empty(),
            "tracked update title must not be empty"
        );
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(item) = tx
            .query_row(
                &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
                [&req.item_id],
                read_tracked_item,
            )
            .optional()?
        else {
            bail!("tracked item `{}` does not exist", req.item_id);
        };

        if req.require_active && item.status != "active" {
            return Ok(AppendTrackedUpdateOutcome::InactiveItem { item });
        }

        let source_kind = req
            .source_kind
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let source_event_id = req
            .source_event_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        if let (Some(sk), Some(seid)) = (source_kind, source_event_id)
            && let Some(existing) = tx
                .query_row(
                    &format!(
                        "SELECT {UPDATE_COLS} FROM tracked_item_updates
                         WHERE item_id = ?1 AND source_kind = ?2 AND source_event_id = ?3"
                    ),
                    params![req.item_id, sk, seid],
                    read_tracked_update,
                )
                .optional()?
        {
            return Ok(AppendTrackedUpdateOutcome::Deduplicated { item, existing });
        }

        let update_id = req
            .update_id
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| format!("upd_{}", Uuid::now_v7().simple()));
        if let Some(existing) = tx
            .query_row(
                &format!("SELECT {UPDATE_COLS} FROM tracked_item_updates WHERE update_id = ?1"),
                [&update_id],
                read_tracked_update,
            )
            .optional()?
        {
            ensure!(
                existing.item_id == req.item_id,
                "tracked update_id `{update_id}` belongs to another tracked item `{}`",
                existing.item_id
            );
            return Ok(AppendTrackedUpdateOutcome::Deduplicated { item, existing });
        }

        let now = now_ms();
        let effective_at = req.effective_at_ms.unwrap_or(now);
        let next_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(seq), 0) + 1 FROM tracked_item_updates WHERE item_id = ?1",
            [&req.item_id],
            |r| r.get(0),
        )?;

        tx.execute(
            "INSERT INTO tracked_item_updates (
                update_id, item_id, seq, title, current_state, description,
                effective_at_ms, created_at_ms, source_kind, source_event_id, source_ref, notified
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
            params![
                update_id,
                req.item_id,
                next_seq,
                req.title.trim(),
                req.current_state.trim(),
                req.description.trim(),
                effective_at,
                now,
                source_kind,
                source_event_id,
                req.source_ref
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty()),
                i64::from(req.notified),
            ],
        )?;

        let top_state: String = tx.query_row(
            "SELECT current_state FROM tracked_item_updates
             WHERE item_id = ?1
             ORDER BY effective_at_ms DESC, seq DESC LIMIT 1",
            [&req.item_id],
            |r| r.get(0),
        )?;
        tx.execute(
            "UPDATE tracked_items
             SET current_state = ?2, updated_at_ms = MAX(updated_at_ms + 1, ?3)
             WHERE item_id = ?1",
            params![req.item_id, top_state, now],
        )?;

        let updated_item = tx.query_row(
            &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
            [&req.item_id],
            read_tracked_item,
        )?;
        let update = tx.query_row(
            &format!("SELECT {UPDATE_COLS} FROM tracked_item_updates WHERE update_id = ?1"),
            [&update_id],
            read_tracked_update,
        )?;
        tx.commit()?;
        Ok(AppendTrackedUpdateOutcome::Appended {
            item: updated_item,
            update,
        })
    }

    pub fn update_tracked_item_metadata(
        &self,
        item_id: &str,
        title: Option<&str>,
        background: Option<&str>,
        cal_event_id: Option<&str>,
        cal_todo_id: Option<&str>,
        refs: Option<&[String]>,
    ) -> Result<Option<TrackedItemRecord>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(existing) = tx
            .query_row(
                &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
                [item_id],
                read_tracked_item,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let next_title = title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&existing.title);
        let next_bg = background.map(str::trim).unwrap_or(&existing.background);
        let next_ev = match cal_event_id {
            Some(raw) => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            None => existing.cal_event_id.as_deref(),
        };
        let next_todo = match cal_todo_id {
            Some(raw) => {
                let trimmed = raw.trim();
                (!trimmed.is_empty()).then_some(trimmed)
            }
            None => existing.cal_todo_id.as_deref(),
        };
        let next_refs = serde_json::to_string(refs.unwrap_or(&existing.refs))?;
        let now = now_ms();
        tx.execute(
            "UPDATE tracked_items
             SET title = ?2, background = ?3, cal_event_id = ?4, cal_todo_id = ?5, refs_json = ?6,
                 updated_at_ms = MAX(updated_at_ms + 1, ?7)
             WHERE item_id = ?1",
            params![item_id, next_title, next_bg, next_ev, next_todo, next_refs, now],
        )?;
        let saved = tx.query_row(
            &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
            [item_id],
            read_tracked_item,
        )?;
        tx.commit()?;
        Ok(Some(saved))
    }

    pub fn get_tracked_item(&self, item_id: &str) -> Result<Option<TrackedItemRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
                [item_id],
                read_tracked_item,
            )
            .optional()?)
    }

    pub fn is_tracked_item_active(&self, item_id: &str) -> Result<bool> {
        Ok(self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM tracked_items WHERE item_id = ?1 AND status = 'active')
             AND NOT EXISTS(SELECT 1 FROM runtime_kv WHERE key = 'cal_tracking_paused:' || ?1 AND value_json = '1')",
            [item_id],
            |r| r.get(0),
        )?)
    }

    pub fn get_tracked_item_with_timeline(
        &self,
        item_id: &str,
        update_limit: usize,
    ) -> Result<Option<(TrackedItemRecord, Vec<TrackedItemUpdateRecord>)>> {
        Ok(self
            .get_tracked_item_with_timeline_page(item_id, update_limit, None)?
            .map(|(item, updates, _)| (item, updates)))
    }

    pub fn get_tracked_item_with_timeline_page(
        &self,
        item_id: &str,
        update_limit: usize,
        before_cursor: Option<(i64, i64)>,
    ) -> Result<Option<(TrackedItemRecord, Vec<TrackedItemUpdateRecord>, bool)>> {
        let conn = self.lock();
        let Some(item) = conn
            .query_row(
                &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
                [item_id],
                read_tracked_item,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let page_size = update_limit.max(1);
        let fetch_limit = (page_size.saturating_add(1)) as i64;
        let mut updates = match before_cursor {
            None => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {UPDATE_COLS} FROM tracked_item_updates
                     WHERE item_id = ?1
                     ORDER BY effective_at_ms DESC, seq DESC
                     LIMIT ?2"
                ))?;
                let rows = stmt.query_map(params![item_id, fetch_limit], read_tracked_update)?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            }
            Some((cursor_eff_ms, cursor_seq)) => {
                let mut stmt = conn.prepare(&format!(
                    "SELECT {UPDATE_COLS} FROM tracked_item_updates
                     WHERE item_id = ?1
                       AND (effective_at_ms < ?2 OR (effective_at_ms = ?2 AND seq < ?3))
                     ORDER BY effective_at_ms DESC, seq DESC
                     LIMIT ?4"
                ))?;
                let rows = stmt.query_map(
                    params![item_id, cursor_eff_ms, cursor_seq, fetch_limit],
                    read_tracked_update,
                )?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            }
        };
        let has_more = updates.len() > page_size;
        if has_more {
            updates.truncate(page_size);
        }
        Ok(Some((item, updates, has_more)))
    }

    pub fn list_tracked_items(
        &self,
        status: Option<&str>,
        query: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TrackedItemRecord>> {
        self.list_tracked_items_scoped(status, query, None, None, limit)
    }

    pub fn list_tracked_items_scoped(
        &self,
        status: Option<&str>,
        query: Option<&str>,
        channel: Option<&str>,
        chat_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TrackedItemRecord>> {
        let conn = self.lock();
        let pattern = query
            .map(str::trim)
            .filter(|q| !q.is_empty())
            .map(|q| format!("%{}%", q.to_lowercase()));
        let mut stmt = conn.prepare(&format!(
            "SELECT {ITEM_COLS} FROM tracked_items
             WHERE (?1 IS NULL
                    OR (?1 = 'completed' AND status = 'completed')
                    OR (?1 IN ('active', 'paused') AND status = 'active'
                        AND (?1 = 'paused') = EXISTS(
                            SELECT 1 FROM runtime_kv
                            WHERE key = 'cal_tracking_paused:' || tracked_items.item_id AND value_json = '1'
                        )))
               AND (?2 IS NULL
                    OR LOWER(title) LIKE ?2
                    OR LOWER(background) LIKE ?2
                    OR LOWER(current_state) LIKE ?2
                    OR LOWER(item_id) LIKE ?2)
               AND (
                    ?4 IS NULL
                    OR (origin_chat_id = ?4 AND (?3 IS NULL OR origin_channel IS NULL OR origin_channel = ?3))
                    OR (origin_chat_id IS NULL AND origin_channel IS NULL)
               )
             ORDER BY CASE WHEN status = 'active' THEN 0 ELSE 1 END, updated_at_ms DESC
             LIMIT ?5"
        ))?;
        let rows = stmt.query_map(
            params![status, pattern, channel, chat_id, limit.max(1) as i64],
            read_tracked_item,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Selects a small, high-signal subset of active tracked items scoped to the authorized
    /// `(channel, chat_id)` (plus relevant unowned items) without leaking private items across chats.
    pub fn relevant_tracked_items_for_turn(
        &self,
        user_input: &str,
        channel: Option<&str>,
        chat_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TrackedItemRecord>> {
        if limit == 0 {
            return Ok(Vec::new());
        }
        let scoped = {
            let conn = self.lock();
            let mut stmt = conn.prepare(&format!(
                "SELECT {ITEM_COLS} FROM tracked_items
                 WHERE status = 'active'
                   AND (
                     (?1 IS NOT NULL
                      AND origin_chat_id = ?1
                      AND (?2 IS NULL OR origin_channel IS NULL OR origin_channel = ?2))
                     OR (origin_chat_id IS NULL AND origin_channel IS NULL)
                   )
                 ORDER BY updated_at_ms DESC"
            ))?;
            let rows = stmt.query_map(params![chat_id, channel], read_tracked_item)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if scoped.is_empty() {
            return Ok(Vec::new());
        }
        let input_lower = user_input.to_lowercase();
        let score = |item: &TrackedItemRecord| -> i64 {
            let mut s = 0i64;
            if chat_id.is_some()
                && item.origin_chat_id.as_deref() == chat_id
                && (channel.is_none()
                    || item.origin_channel.is_none()
                    || item.origin_channel.as_deref() == channel)
            {
                s += 10;
            }
            for field in [&item.title, &item.current_state, &item.background] {
                for token in tokenize_for_match(field) {
                    if input_lower.contains(&token) {
                        s += 25;
                    }
                }
            }
            s
        };
        let mut active: Vec<(i64, TrackedItemRecord)> = scoped
            .into_iter()
            .filter_map(|item| {
                let s = score(&item);
                // When inside a specific chat, only inject unowned items if they actually match the turn.
                if chat_id.is_some() && item.origin_chat_id.is_none() && s == 0 {
                    None
                } else {
                    Some((s, item))
                }
            })
            .collect();
        active.sort_by(|(sa, a), (sb, b)| {
            sb.cmp(sa).then_with(|| b.updated_at_ms.cmp(&a.updated_at_ms))
        });
        active.truncate(limit);
        Ok(active.into_iter().map(|(_, item)| item).collect())
    }

    pub fn is_tracked_item_cal_paused(&self, item_id: &str) -> Result<bool> {
        let key = format!("cal_tracking_paused:{item_id}");
        Ok(self
            .get_kv(&key)?
            .is_some_and(|v| v.trim() == "1"))
    }

    pub fn set_tracked_item_cal_paused(&self, item_id: &str, paused: bool) -> Result<()> {
        let key = format!("cal_tracking_paused:{item_id}");
        if paused {
            self.set_kv(&key, "1")
        } else {
            self.delete_kv(&key)
        }
    }

    /// Mirrors Muse `tracking.set_status(goal_id, status, reason)`:
    /// Atomically updates status & reason, and on `'completed'` tears down dedicated hooks
    /// (plus queued wakes/handoffs), linked cron tasks, shared hook subscriptions, pending
    /// background research wakeups, and pending tracking outbox notifications.
    pub fn set_tracked_item_status(
        &self,
        item_id: &str,
        status: &str,
        reason: Option<&str>,
    ) -> Result<Option<TrackedItemRecord>> {
        ensure!(
            matches!(status, "active" | "paused" | "completed"),
            "tracked item status must be `active`, `paused` or `completed`"
        );
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = now_ms();
        let clean_reason = reason.map(str::trim).filter(|s| !s.is_empty());
        let changed = tx.execute(
            "UPDATE tracked_items
             SET status = ?2,
                 status_reason = CASE WHEN ?2 = 'active' THEN ?3 ELSE COALESCE(?3, status_reason) END,
                 updated_at_ms = MAX(updated_at_ms + 1, ?4)
             WHERE item_id = ?1",
            params![item_id, if status == "paused" { "active" } else { status }, clean_reason, now],
        )?;
        if changed == 0 {
            return Ok(None);
        }
        let pause_key = format!("cal_tracking_paused:{item_id}");
        if status == "paused" {
            Self::set_kv_in(&tx, &pause_key, "1")?;
        } else {
            tx.execute("DELETE FROM runtime_kv WHERE key = ?1", [pause_key])?;
        }

        if status == "completed" {
            // 1. Disable dedicated non-builtin hooks bound exclusively to this item (not still shared by another active item),
            //    and retire their queued hook_wake and worker_handoff wakeups.
            let disabled_hooks = {
                let mut stmt = tx.prepare(
                    "UPDATE hooks
                     SET enabled = 0, updated_at_ms = ?2
                     WHERE builtin = 0
                       AND name NOT IN ('hub-digest', 'hub-urgent', 'cal-reminders')
                       AND name IN (
                           SELECT target_name FROM tracked_item_subscriptions
                           WHERE item_id = ?1 AND kind = 'dedicated_hook' AND active = 1
                       )
                       AND NOT EXISTS (
                           SELECT 1 FROM tracked_item_subscriptions AS other
                           JOIN tracked_items AS ti ON ti.item_id = other.item_id
                           WHERE other.target_name = hooks.name
                             AND other.item_id != ?1
                             AND other.active = 1
                             AND ti.status = 'active'
                       )
                     RETURNING name",
                )?;
                let rows = stmt.query_map(params![item_id, now], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for hname in &disabled_hooks {
                let ck = format!("hook:{hname}");
                let lo = format!("hook:{hname}:");
                let hi = format!("hook:{hname};");
                tx.execute(
                    "UPDATE wakeup_events
                     SET status = 'done', updated_at_ms = ?4
                     WHERE status = 'pending'
                       AND source_kind = 'hook_wake'
                       AND (coalesce_key = ?1 OR (event_id >= ?2 AND event_id < ?3))",
                    params![ck, lo, hi, now],
                )?;
                tx.execute(
                    "UPDATE wakeup_events
                     SET status = 'done', updated_at_ms = ?2
                     WHERE status = 'pending'
                       AND source_kind = 'worker_handoff'
                       AND json_valid(payload_json)
                       AND json_extract(payload_json, '$.hook_name') = ?1
                       AND COALESCE(json_extract(payload_json, '$.is_circuit_breaker_alert'), 0) = 0",
                    params![hname, now],
                )?;
            }

            // 2. Cancel linked scheduled cron tasks (by column or subscription) & their pending timer wakeups.
            let cron_ids = {
                let mut stmt = tx.prepare(
                    "SELECT task_id FROM scheduled_cron_tasks
                     WHERE status = 'active'
                       AND (
                         tracked_item_id = ?1
                         OR task_id IN (
                           SELECT target_name FROM tracked_item_subscriptions
                           WHERE item_id = ?1 AND kind = 'cron' AND active = 1
                         )
                       )",
                )?;
                let rows = stmt.query_map([item_id], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            tx.execute(
                "UPDATE scheduled_cron_tasks
                 SET status = 'cancelled',
                     cancel_reason = COALESCE(?2, '关联跟踪项已结束'),
                     updated_at_ms = ?3
                 WHERE status = 'active'
                   AND (
                     tracked_item_id = ?1
                     OR task_id IN (
                       SELECT target_name FROM tracked_item_subscriptions
                       WHERE item_id = ?1 AND kind = 'cron' AND active = 1
                     )
                   )",
                params![item_id, clean_reason, now],
            )?;
            let job_ids = {
                let mut stmt = tx.prepare(
                    "SELECT job_id FROM scheduled_jobs
                     WHERE status != 'cancelled'
                       AND (
                         tracked_item_id = ?1
                         OR job_id IN (
                           SELECT target_name FROM tracked_item_subscriptions
                           WHERE item_id = ?1 AND kind = 'cron' AND active = 1
                         )
                       )",
                )?;
                let rows = stmt.query_map([item_id], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            tx.execute(
                "UPDATE scheduled_jobs
                 SET version = version + 1,
                     enabled = 0,
                     status = 'cancelled',
                     status_reason = COALESCE(?2, '关联跟踪项已结束'),
                     next_planned_at_ms = NULL,
                     next_worker_at_ms = NULL,
                     next_deliver_at_ms = NULL,
                     updated_at_ms = ?3
                 WHERE status != 'cancelled'
                   AND (
                     tracked_item_id = ?1
                     OR job_id IN (
                       SELECT target_name FROM tracked_item_subscriptions
                       WHERE item_id = ?1 AND kind = 'cron' AND active = 1
                     )
                   )",
                params![item_id, clean_reason, now],
            )?;
            for cid in cron_ids.into_iter().chain(job_ids) {
                let lo = format!("cron:{cid}:");
                let hi = format!("cron:{cid};");
                let jw_lo = format!("job_worker:occ:{cid}:");
                let jw_hi = format!("job_worker:occ:{cid};");
                let jd_lo = format!("job_delivery:occ:{cid}:");
                let jd_hi = format!("job_delivery:occ:{cid};");
                tx.execute(
                    "UPDATE job_worker_reports
                     SET delivery_status = 'aborted',
                         decision = 'skip',
                         decision_reason = COALESCE(?2, '关联跟踪项已结束'),
                         defer_until_ms = NULL,
                         defer_condition = NULL,
                         decided_at_ms = ?3,
                         updated_at_ms = ?3
                     WHERE job_id = ?1 AND delivery_status IN ('pending_selection', 'deferred')",
                    params![cid, clean_reason, now],
                )?;
                tx.execute(
                    "UPDATE job_occurrences
                     SET status = 'cancelled', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
                     WHERE job_id = ?1 AND status IN ('queued', 'running', 'report_ready')",
                    params![cid, now],
                )?;
                tx.execute(
                    "UPDATE wakeup_events
                     SET status = 'done', updated_at_ms = ?7
                     WHERE status = 'pending'
                       AND (
                         (event_id >= ?1 AND event_id < ?2)
                         OR (event_id >= ?3 AND event_id < ?4)
                         OR (event_id >= ?5 AND event_id < ?6)
                       )",
                    params![lo, hi, jw_lo, jw_hi, jd_lo, jd_hi, now],
                )?;
            }

            // 3. Unsubscribe from shared hooks & mark all subscriptions inactive.
            tx.execute(
                "UPDATE tracked_item_subscriptions
                 SET active = 0, updated_at_ms = ?2
                 WHERE item_id = ?1 AND active = 1",
                params![item_id, now],
            )?;

            // 4. Cancel pending queued research wakeups & candidate proactivity reports for this item.
            let tr_lo = format!("track_research:{item_id}:");
            let tr_hi = format!("track_research:{item_id};");
            let tr_ck = format!("track_research:{item_id}");
            tx.execute(
                "UPDATE wakeup_events
                 SET status = 'done', updated_at_ms = ?4
                 WHERE status = 'pending'
                   AND ((event_id >= ?1 AND event_id < ?2) OR coalesce_key = ?3)",
                params![tr_lo, tr_hi, tr_ck, now],
            )?;
            tx.execute(
                "DELETE FROM proactive_research_state WHERE subject_key = ?1",
                [super::proactivity::research_subject_key("tracked_item", item_id)],
            )?;
            let aborted_reports = {
                let mut stmt = tx.prepare(
                    "UPDATE proactivity_reports
                     SET delivery_status = 'aborted',
                         decision = 'skip',
                         decision_reason = COALESCE(?2, '关联跟踪项已结束'),
                         defer_until_ms = NULL,
                         defer_condition = NULL,
                         decided_at_ms = ?3,
                         updated_at_ms = ?3
                     WHERE tracked_item_id = ?1
                       AND delivery_status IN ('pending_selection', 'deferred')
                     RETURNING report_id",
                )?;
                let rows =
                    stmt.query_map(params![item_id, clean_reason, now], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for rid in aborted_reports {
                let ev_id = format!("{}{rid}", super::proactivity::PROACTIVITY_DELIVERY_EVENT_PREFIX);
                tx.execute(
                    "UPDATE wakeup_events SET status = 'done', updated_at_ms = ?2
                     WHERE status = 'pending' AND event_id = ?1",
                    params![ev_id, now],
                )?;
            }

            // 5. Suppress any pending outbound tracking notifications associated with this item.
            let pending_deliveries = {
                let mut stmt = tx.prepare(
                    "SELECT delivery_id FROM outbound_deliveries
                     WHERE status = 'pending'
                       AND (
                         delivery_id IN (
                           SELECT delivery_id FROM tracking_research_runs
                           WHERE item_id = ?1 AND delivery_id IS NOT NULL
                         )
                         OR (
                           kind = 'chat_reply'
                           AND json_valid(payload_json)
                           AND json_extract(payload_json, '$.tracked_item_id') = ?1
                         )
                       )",
                )?;
                let rows = stmt.query_map([item_id], |r| r.get::<_, String>(0))?;
                rows.collect::<rusqlite::Result<Vec<_>>>()?
            };
            for did in pending_deliveries {
                tx.execute(
                    "UPDATE outbound_deliveries
                     SET status = 'sent', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
                     WHERE delivery_id = ?1 AND status = 'pending'",
                    params![did, now],
                )?;
                let outbox_ev = format!("outbox:{did}");
                tx.execute(
                    "UPDATE wakeup_events
                     SET status = 'done', updated_at_ms = ?2
                     WHERE status = 'pending' AND event_id = ?1",
                    params![outbox_ev, now],
                )?;
            }
        } else if status == "active" {
            let skey = super::proactivity::research_subject_key("tracked_item", item_id);
            tx.execute(
                "INSERT INTO proactive_research_state (
                    subject_key, subject_kind, subject_id, consecutive_no_progress,
                    cooldown_until_ms, last_checked_at_ms, last_progress_at_ms,
                    last_clue_marker, daily_date, daily_run_count, updated_at_ms
                 ) VALUES (?1, 'tracked_item', ?2, 0, 0, NULL, ?3, NULL, '', 0, ?3)
                 ON CONFLICT(subject_key) DO UPDATE SET
                    consecutive_no_progress = 0,
                    cooldown_until_ms = 0,
                    updated_at_ms = ?3",
                params![skey, item_id, now],
            )?;
        }

        let updated = tx.query_row(
            &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
            [item_id],
            read_tracked_item,
        )?;
        tx.commit()?;
        Ok(Some(updated))
    }

    // ---- Tracked Item Subscriptions & Proactivity Research Runs ----

    pub fn upsert_tracked_item_subscription(
        &self,
        item_id: &str,
        kind: &str,
        target_name: &str,
        source_filter: Option<&str>,
        conversation_filter: Option<&str>,
        keywords: &[String],
    ) -> Result<TrackedItemSubscription> {
        ensure!(
            matches!(kind, "shared_hook" | "dedicated_hook" | "cron"),
            "invalid subscription kind `{kind}`"
        );
        if kind == "dedicated_hook" {
            ensure!(
                !matches!(target_name, "hub-digest" | "hub-urgent" | "cal-reminders"),
                "built-in hook `{target_name}` cannot be bound as `dedicated_hook`; use `shared_hook` instead"
            );
        }
        let sub_id = format!("sub_{kind}_{item_id}_{target_name}");
        let now = now_ms();
        let kw_json = serde_json::to_string(keywords)?;
        let conn = self.lock();
        let is_active: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM tracked_items WHERE item_id = ?1 AND status = 'active')",
            [item_id],
            |r| r.get(0),
        )?;
        ensure!(
            is_active,
            "cannot bind subscription to missing or completed tracked item `{item_id}`"
        );
        conn.execute(
            "INSERT INTO tracked_item_subscriptions (
                sub_id, item_id, kind, target_name, source_filter, conversation_filter,
                keywords_json, active, created_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 1, ?8, ?8)
            ON CONFLICT(sub_id) DO UPDATE SET
                source_filter = excluded.source_filter,
                conversation_filter = excluded.conversation_filter,
                keywords_json = excluded.keywords_json,
                active = 1,
                updated_at_ms = excluded.updated_at_ms",
            params![
                sub_id,
                item_id,
                kind,
                target_name,
                source_filter.map(str::trim).filter(|s| !s.is_empty()),
                conversation_filter.map(str::trim).filter(|s| !s.is_empty()),
                kw_json,
                now,
            ],
        )?;
        Ok(conn.query_row(
            &format!("SELECT {SUB_COLS} FROM tracked_item_subscriptions WHERE sub_id = ?1"),
            [&sub_id],
            read_subscription,
        )?)
    }

    pub fn list_tracked_item_subscriptions(
        &self,
        item_id: &str,
        active_only: bool,
    ) -> Result<Vec<TrackedItemSubscription>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {SUB_COLS} FROM tracked_item_subscriptions
             WHERE item_id = ?1 AND (?2 = 0 OR active = 1)
             ORDER BY created_at_ms ASC"
        ))?;
        let rows = stmt.query_map(params![item_id, i64::from(active_only)], read_subscription)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn active_subscriptions_for_hook(
        &self,
        hook_name: &str,
    ) -> Result<Vec<(TrackedItemRecord, TrackedItemSubscription)>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT
                i.item_id, i.title, i.background, i.status, i.status_reason, i.current_state,
                i.cal_event_id, i.cal_todo_id, i.refs_json, i.origin_channel, i.origin_chat_id,
                i.created_at_ms, i.updated_at_ms,
                s.sub_id, s.item_id, s.kind, s.target_name, s.source_filter, s.conversation_filter,
                s.keywords_json, s.active, s.created_at_ms, s.updated_at_ms
             FROM tracked_item_subscriptions AS s
             JOIN tracked_items AS i ON i.item_id = s.item_id
             WHERE s.active = 1
               AND i.status = 'active'
               AND s.kind IN ('shared_hook', 'dedicated_hook')
               AND s.target_name = ?1
             ORDER BY s.created_at_ms ASC",
        )?;
        let rows = stmt.query_map([hook_name], |row| {
            let refs_raw: String = row.get(8)?;
            let item = TrackedItemRecord {
                item_id: row.get(0)?,
                title: row.get(1)?,
                background: row.get(2)?,
                status: row.get(3)?,
                status_reason: row.get(4)?,
                current_state: row.get(5)?,
                cal_event_id: row.get(6)?,
                cal_todo_id: row.get(7)?,
                refs: serde_json::from_str(&refs_raw).unwrap_or_default(),
                origin_channel: row.get(9)?,
                origin_chat_id: row.get(10)?,
                created_at_ms: row.get(11)?,
                updated_at_ms: row.get(12)?,
            };
            let kw_raw: String = row.get(19)?;
            let sub = TrackedItemSubscription {
                sub_id: row.get(13)?,
                item_id: row.get(14)?,
                kind: row.get(15)?,
                target_name: row.get(16)?,
                source_filter: row.get(17)?,
                conversation_filter: row.get(18)?,
                keywords: serde_json::from_str(&kw_raw).unwrap_or_default(),
                active: row.get::<_, i64>(20)? != 0,
                created_at_ms: row.get(21)?,
                updated_at_ms: row.get(22)?,
            };
            Ok((item, sub))
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn record_tracking_research_run(&self, run: &TrackingResearchRun) -> Result<()> {
        self.lock().execute(
            "INSERT OR REPLACE INTO tracking_research_runs (
                run_id, item_id, trigger_kind, appended_updates, decision,
                reason, summary, delivery_id, delivered, created_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                run.run_id,
                run.item_id,
                run.trigger_kind,
                run.appended_updates as i64,
                run.decision,
                run.reason,
                run.summary,
                run.delivery_id,
                i64::from(run.delivered),
                run.created_at_ms,
            ],
        )?;
        Ok(())
    }

    pub fn mark_tracking_research_delivered(&self, delivery_id: &str) -> Result<()> {
        self.lock().execute(
            "UPDATE tracking_research_runs SET delivered = 1 WHERE delivery_id = ?1",
            [delivery_id],
        )?;
        Ok(())
    }

    pub fn tracked_item_id_for_delivery(&self, delivery_id: &str) -> Result<Option<String>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT item_id FROM tracking_research_runs WHERE delivery_id = ?1 LIMIT 1",
                [delivery_id],
                |r| r.get(0),
            )
            .optional()?)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn commit_tracking_research_report(
        &self,
        run_id: &str,
        item_id: &str,
        trigger_kind: &str,
        updates: &[ValidatedProposedTrackedUpdate],
        should_notify: bool,
        notify_reason: Option<&str>,
        summary: &str,
        override_channel: Option<&str>,
        override_chat_id: Option<&str>,
        linked_cron_task_id: Option<&str>,
    ) -> Result<TrackingResearchRun> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = tx
            .query_row(
                "SELECT run_id, item_id, trigger_kind, appended_updates, decision,
                        reason, summary, delivery_id, delivered, created_at_ms
                 FROM tracking_research_runs
                 WHERE run_id = ?1",
                [run_id],
                |row| {
                    Ok(TrackingResearchRun {
                        run_id: row.get(0)?,
                        item_id: row.get(1)?,
                        trigger_kind: row.get(2)?,
                        appended_updates: row.get::<_, i64>(3)?.max(0) as usize,
                        decision: row.get(4)?,
                        reason: row.get(5)?,
                        summary: row.get(6)?,
                        delivery_id: row.get(7)?,
                        delivered: row.get::<_, i64>(8)? != 0,
                        created_at_ms: row.get(9)?,
                    })
                },
            )
            .optional()?
        {
            return Ok(existing);
        }

        let now = now_ms();
        let insert_run = |tx: &rusqlite::Transaction<'_>, run: &TrackingResearchRun| -> Result<()> {
            tx.execute(
                "INSERT INTO tracking_research_runs (
                    run_id, item_id, trigger_kind, appended_updates, decision,
                    reason, summary, delivery_id, delivered, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                params![
                    run.run_id,
                    run.item_id,
                    run.trigger_kind,
                    run.appended_updates as i64,
                    run.decision,
                    run.reason,
                    run.summary,
                    run.delivery_id,
                    i64::from(run.delivered),
                    run.created_at_ms,
                ],
            )?;
            Ok(())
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
                let aborted = TrackingResearchRun {
                    run_id: run_id.to_owned(),
                    item_id: item_id.to_owned(),
                    trigger_kind: trigger_kind.to_owned(),
                    appended_updates: 0,
                    decision: "inactive_abort".into(),
                    reason: "关联定时任务已取消，跳过迟到结果".into(),
                    summary: String::new(),
                    delivery_id: None,
                    delivered: false,
                    created_at_ms: now,
                };
                insert_run(&tx, &aborted)?;
                tx.commit()?;
                return Ok(aborted);
            }
        }

        let Some(current_item) = tx
            .query_row(
                &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
                [item_id],
                read_tracked_item,
            )
            .optional()?
        else {
            let aborted = TrackingResearchRun {
                run_id: run_id.to_owned(),
                item_id: item_id.to_owned(),
                trigger_kind: trigger_kind.to_owned(),
                appended_updates: 0,
                decision: "inactive_abort".into(),
                reason: "写入前复核：跟踪项不存在".into(),
                summary: String::new(),
                delivery_id: None,
                delivered: false,
                created_at_ms: now,
            };
            insert_run(&tx, &aborted)?;
            tx.commit()?;
            return Ok(aborted);
        };

        if current_item.status != "active" {
            let aborted = TrackingResearchRun {
                run_id: run_id.to_owned(),
                item_id: item_id.to_owned(),
                trigger_kind: trigger_kind.to_owned(),
                appended_updates: 0,
                decision: "inactive_abort".into(),
                reason: "写入前复核：跟踪项已结项，丢弃迟到结果".into(),
                summary: String::new(),
                delivery_id: None,
                delivered: false,
                created_at_ms: now,
            };
            insert_run(&tx, &aborted)?;
            tx.commit()?;
            return Ok(aborted);
        }
        let cal_paused: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM runtime_kv WHERE key = ?1 AND value_json = '1')",
            [format!("cal_tracking_paused:{item_id}")],
            |r| r.get(0),
        )?;
        if cal_paused {
            let aborted = TrackingResearchRun {
                run_id: run_id.to_owned(),
                item_id: item_id.to_owned(),
                trigger_kind: trigger_kind.to_owned(),
                appended_updates: 0,
                decision: "inactive_abort".into(),
                reason: "写入前复核：跟踪项已在 Cal 面板暂停，丢弃迟到结果".into(),
                summary: String::new(),
                delivery_id: None,
                delivered: false,
                created_at_ms: now,
            };
            insert_run(&tx, &aborted)?;
            tx.commit()?;
            return Ok(aborted);
        }

        let mut appended = 0usize;
        for upd in updates {
            let source_kind = upd
                .source_kind
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            let source_event_id = upd
                .source_event_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let (Some(sk), Some(seid)) = (source_kind, source_event_id) {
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
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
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
                    upd.source_ref
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty()),
                    i64::from(should_notify),
                ],
            )?;
            appended += 1;
        }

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
        }

        let (decision, reason, delivery_id) = if should_notify && appended > 0 {
            let latest_item = tx.query_row(
                &format!("SELECT {ITEM_COLS} FROM tracked_items WHERE item_id = ?1"),
                [item_id],
                read_tracked_item,
            )?;
            let did = format!("{}{run_id}", crate::tracking::OUTBOX_TRACKING_PREFIX);
            let reason_text = notify_reason
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or("关键进展或截止变更")
                .to_owned();
            let body = if !summary.trim().is_empty() {
                summary.trim().to_owned()
            } else {
                format!(
                    "【跟踪进展 · {}】{}\n（提醒原因：{}）",
                    latest_item.title, latest_item.current_state, reason_text
                )
            };
            let reply = crate::main_agent::StoredChatReply {
                channel: override_channel
                    .map(str::to_owned)
                    .or(latest_item.origin_channel),
                chat_id: override_chat_id
                    .map(str::to_owned)
                    .or(latest_item.origin_chat_id),
                text: body,
                messages: Vec::new(),
                tracked_item_id: Some(item_id.to_owned()),
                briefing: None,
                reschedule_prompt: false,
                stopped_calendar_update: None,
            };
            super::insert_delivery(&tx, &reply.into_outbox(did.clone())?, true)?;
            ("notify".to_string(), reason_text, Some(did))
        } else {
            let skip_reason = if appended == 0 {
                "无新增有效进展（或重复事件已去重）".to_string()
            } else {
                notify_reason
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("普通进展静默记录，无需打扰用户")
                    .to_owned()
            };
            ("skip".to_string(), skip_reason, None)
        };

        let run = TrackingResearchRun {
            run_id: run_id.to_owned(),
            item_id: item_id.to_owned(),
            trigger_kind: trigger_kind.to_owned(),
            appended_updates: appended,
            decision,
            reason,
            summary: summary.to_owned(),
            delivery_id,
            delivered: false,
            created_at_ms: now,
        };
        insert_run(&tx, &run)?;
        tx.commit()?;
        Ok(run)
    }

    pub fn get_tracking_research_run(&self, run_id: &str) -> Result<Option<TrackingResearchRun>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT run_id, item_id, trigger_kind, appended_updates, decision,
                        reason, summary, delivery_id, delivered, created_at_ms
                 FROM tracking_research_runs
                 WHERE run_id = ?1",
                [run_id],
                |row| {
                    Ok(TrackingResearchRun {
                        run_id: row.get(0)?,
                        item_id: row.get(1)?,
                        trigger_kind: row.get(2)?,
                        appended_updates: row.get::<_, i64>(3)?.max(0) as usize,
                        decision: row.get(4)?,
                        reason: row.get(5)?,
                        summary: row.get(6)?,
                        delivery_id: row.get(7)?,
                        delivered: row.get::<_, i64>(8)? != 0,
                        created_at_ms: row.get(9)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn list_tracking_research_runs(
        &self,
        item_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<TrackingResearchRun>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(
            "SELECT run_id, item_id, trigger_kind, appended_updates, decision,
                    reason, summary, delivery_id, delivered, created_at_ms
             FROM tracking_research_runs
             WHERE (?1 IS NULL OR item_id = ?1)
             ORDER BY created_at_ms DESC
             LIMIT ?2",
        )?;
        let rows = stmt.query_map(params![item_id, limit.max(1) as i64], |row| {
            Ok(TrackingResearchRun {
                run_id: row.get(0)?,
                item_id: row.get(1)?,
                trigger_kind: row.get(2)?,
                appended_updates: row.get::<_, i64>(3)?.max(0) as usize,
                decision: row.get(4)?,
                reason: row.get(5)?,
                summary: row.get(6)?,
                delivery_id: row.get(7)?,
                delivered: row.get::<_, i64>(8)? != 0,
                created_at_ms: row.get(9)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    /// Attach due clues to their scheduled run. Retrying the same run after a
    /// model failure or restart must recover the same inputs.
    pub fn drain_due_pending_tracking_research(
        &self,
        item_id: &str,
        max_available_at_ms: i64,
        run_id: &str,
    ) -> Result<Vec<String>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let lo = format!("track_research:{item_id}:");
        let hi = format!("track_research:{item_id};");
        let ck = format!("track_research:{item_id}");
        let batch = format!("scheduled_clues:{item_id}:{run_id}");
        let rows = {
            let mut stmt = tx.prepare(
                "SELECT event_id, payload_json
                 FROM wakeup_events
                 WHERE (status = 'pending'
                   AND available_at_ms <= ?4
                   AND ((event_id >= ?1 AND event_id < ?2) OR coalesce_key = ?3))
                    OR (status = 'coalesced' AND coalesce_key = ?5)
                 ORDER BY created_at_ms ASC, event_id ASC",
            )?;
            let mapped = stmt.query_map(params![lo, hi, ck, max_available_at_ms, batch], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
            })?;
            mapped.collect::<rusqlite::Result<Vec<_>>>()?
        };
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let now = now_ms();
        let mut clues = Vec::new();
        for (eid, payload_json) in rows {
            if let Ok(val) = serde_json::from_str::<serde_json::Value>(&payload_json) {
                if let Some(arr) = val.get("coalesced").and_then(serde_json::Value::as_array) {
                    for elem in arr {
                        if let Some(ctx) = elem.get("candidate_context").and_then(serde_json::Value::as_str)
                            && !ctx.trim().is_empty()
                        {
                            clues.push(ctx.to_owned());
                        }
                    }
                } else if let Some(ctx) = val.get("candidate_context").and_then(serde_json::Value::as_str)
                    && !ctx.trim().is_empty()
                {
                    clues.push(ctx.to_owned());
                }
            }
            tx.execute(
                "UPDATE wakeup_events SET status = 'coalesced', updated_at_ms = ?2, coalesce_key = ?3
                 WHERE event_id = ?1 AND status = 'pending'",
                params![eid, now, batch],
            )?;
        }
        tx.commit()?;
        Ok(clues)
    }
}

pub fn is_tracked_item_visible_to(
    item: &TrackedItemRecord,
    channel: Option<&str>,
    chat_id: Option<&str>,
) -> bool {
    let Some(cid) = chat_id else {
        return true;
    };
    if item.origin_chat_id.is_none() && item.origin_channel.is_none() {
        return true;
    }
    item.origin_chat_id.as_deref() == Some(cid)
        && (channel.is_none()
            || item.origin_channel.is_none()
            || item.origin_channel.as_deref() == channel)
}

pub fn validate_tracked_item_id(id: &str) -> Result<()> {
    ensure!(
        !id.is_empty()
            && id.len() <= 64
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
        "tracked item_id must contain 1–64 ASCII letters, digits, hyphens or underscores"
    );
    Ok(())
}

fn tokenize_for_match(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    for word in text
        .to_lowercase()
        .split(|c: char| c.is_whitespace() || "，。！？、：；,.!?:;()（）[]【】\"'“”".contains(c))
    {
        let trimmed = word.trim();
        if trimmed.chars().count() >= 2 {
            out.push(trimmed.to_owned());
            // Also emit 2-char CJK bigrams for natural Chinese substring matching (e.g. "寒假比赛报名" -> "比赛").
            let chars: Vec<char> = trimmed.chars().collect();
            if chars.len() > 2 && chars.iter().any(|c| !c.is_ascii()) {
                for win in chars.windows(2).take(12) {
                    out.push(win.iter().collect());
                }
            }
        }
    }
    out
}
