use std::collections::HashSet;

use anyhow::{Result, anyhow, bail, ensure};
use jiff::{Timestamp, tz::TimeZone};
use rusqlite::{Connection, OptionalExtension, Row, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use uuid::Uuid;

use crate::main_agent::StoredChatReply;
use crate::scheduler::cron::{cron_matches_at, parse_five_field_cron, validate_and_next_occurrence_ms};

use super::{
    NewWakeupEvent, OutboundDeliveryRecord, PRIORITY_OUTBOX, PRIORITY_TIMER_TASK,
    PRIORITY_WORKER_HANDOFF, Store, insert_delivery,
};

pub const KV_USER_CURRENT_TIMEZONE: &str = "user.current_timezone";
pub const JOB_WORKER_EVENT_PREFIX: &str = "job_worker:";
pub const JOB_DELIVERY_EVENT_PREFIX: &str = "job_delivery:";
pub const OUTBOX_SCHED_PREFIX: &str = "outbox_sched:";
const MINUTE_MS: i64 = 60_000;
const DAY_MS: i64 = 86_400_000;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScheduledJobRecord {
    pub job_id: String,
    pub version: i64,
    pub title: String,
    pub body: String,
    pub owner: String,
    pub schedule_kind: String,
    pub schedule_expr: String,
    pub timezone_ref: String,
    pub timing_mode: String,
    pub window_mins: i64,
    pub prep_lead_mins: i64,
    pub missed_policy: String,
    pub grace_mins: i64,
    pub target_channel: Option<String>,
    pub target_chat_id: Option<String>,
    pub tracked_item_id: Option<String>,
    pub enabled: bool,
    pub status: String,
    pub status_reason: Option<String>,
    pub timeout_secs: i64,
    pub max_retries: i64,
    pub next_planned_at_ms: Option<i64>,
    pub next_worker_at_ms: Option<i64>,
    pub next_deliver_at_ms: Option<i64>,
    pub next_resolved_tz: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobOccurrenceRecord {
    pub occurrence_id: String,
    pub job_id: String,
    pub job_version: i64,
    pub resolved_timezone: String,
    pub planned_at_ms: i64,
    pub worker_dispatch_at_ms: i64,
    pub deliver_not_before_ms: i64,
    pub status: String,
    pub superseded_by: Option<String>,
    pub claim_token: Option<String>,
    pub claim_until_ms: i64,
    pub attempts: i64,
    pub last_error: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobWorkerReportRecord {
    pub occurrence_id: String,
    pub job_id: String,
    pub job_version: i64,
    pub report_markdown: String,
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
pub struct ComputedScheduleSlot {
    pub planned_at_ms: i64,
    pub worker_dispatch_at_ms: i64,
    pub deliver_not_before_ms: i64,
    pub resolved_timezone: String,
}

#[derive(Debug, Clone, Default)]
pub struct ScheduleJobPatch {
    pub title: Option<String>,
    pub body: Option<String>,
    pub schedule_kind: Option<String>,
    pub schedule_expr: Option<String>,
    pub timezone_ref: Option<String>,
    pub timing_mode: Option<String>,
    pub window_mins: Option<i64>,
    pub prep_lead_mins: Option<i64>,
    pub missed_policy: Option<String>,
    pub grace_mins: Option<i64>,
    pub timeout_secs: Option<i64>,
    pub max_retries: Option<i64>,
    pub enabled: Option<bool>,
}

const JOB_COLS: &str = "job_id, version, title, body, owner, schedule_kind, schedule_expr,
    timezone_ref, timing_mode, window_mins, prep_lead_mins, missed_policy, grace_mins,
    target_channel, target_chat_id, tracked_item_id, enabled, status, status_reason,
    timeout_secs, max_retries, next_planned_at_ms, next_worker_at_ms, next_deliver_at_ms,
    next_resolved_tz, created_at_ms, updated_at_ms";

const OCC_COLS: &str = "occurrence_id, job_id, job_version, resolved_timezone, planned_at_ms,
    worker_dispatch_at_ms, deliver_not_before_ms, status, superseded_by, claim_token,
    claim_until_ms, attempts, last_error, created_at_ms, updated_at_ms";

const REPORT_COLS: &str = "occurrence_id, job_id, job_version, report_markdown, delivery_status,
    decision, decision_reason, defer_until_ms, defer_condition, delivery_id, created_at_ms,
    decided_at_ms, updated_at_ms";

fn read_job(row: &Row<'_>) -> rusqlite::Result<ScheduledJobRecord> {
    Ok(ScheduledJobRecord {
        job_id: row.get(0)?,
        version: row.get(1)?,
        title: row.get(2)?,
        body: row.get(3)?,
        owner: row.get(4)?,
        schedule_kind: row.get(5)?,
        schedule_expr: row.get(6)?,
        timezone_ref: row.get(7)?,
        timing_mode: row.get(8)?,
        window_mins: row.get(9)?,
        prep_lead_mins: row.get(10)?,
        missed_policy: row.get(11)?,
        grace_mins: row.get(12)?,
        target_channel: row.get(13)?,
        target_chat_id: row.get(14)?,
        tracked_item_id: row.get(15)?,
        enabled: row.get::<_, i64>(16)? != 0,
        status: row.get(17)?,
        status_reason: row.get(18)?,
        timeout_secs: row.get(19)?,
        max_retries: row.get(20)?,
        next_planned_at_ms: row.get(21)?,
        next_worker_at_ms: row.get(22)?,
        next_deliver_at_ms: row.get(23)?,
        next_resolved_tz: row.get(24)?,
        created_at_ms: row.get(25)?,
        updated_at_ms: row.get(26)?,
    })
}

fn read_occurrence(row: &Row<'_>) -> rusqlite::Result<JobOccurrenceRecord> {
    Ok(JobOccurrenceRecord {
        occurrence_id: row.get(0)?,
        job_id: row.get(1)?,
        job_version: row.get(2)?,
        resolved_timezone: row.get(3)?,
        planned_at_ms: row.get(4)?,
        worker_dispatch_at_ms: row.get(5)?,
        deliver_not_before_ms: row.get(6)?,
        status: row.get(7)?,
        superseded_by: row.get(8)?,
        claim_token: row.get(9)?,
        claim_until_ms: row.get(10)?,
        attempts: row.get(11)?,
        last_error: row.get(12)?,
        created_at_ms: row.get(13)?,
        updated_at_ms: row.get(14)?,
    })
}

fn read_report(row: &Row<'_>) -> rusqlite::Result<JobWorkerReportRecord> {
    Ok(JobWorkerReportRecord {
        occurrence_id: row.get(0)?,
        job_id: row.get(1)?,
        job_version: row.get(2)?,
        report_markdown: row.get(3)?,
        delivery_status: row.get(4)?,
        decision: row.get(5)?,
        decision_reason: row.get(6)?,
        defer_until_ms: row.get(7)?,
        defer_condition: row.get(8)?,
        delivery_id: row.get(9)?,
        created_at_ms: row.get(10)?,
        decided_at_ms: row.get(11)?,
        updated_at_ms: row.get(12)?,
    })
}

pub fn occurrence_id_for(job_id: &str, planned_at_ms: i64) -> String {
    format!("occ:{job_id}:{planned_at_ms}")
}

fn deterministic_seed(job_id: &str, version: i64, base_ms: i64) -> u64 {
    let digest = Sha256::digest(format!("{job_id}:v{version}:{base_ms}").as_bytes());
    let mut bytes = [0u8; 8];
    bytes.copy_from_slice(&digest[..8]);
    u64::from_le_bytes(bytes)
}

fn parse_hhmm(raw: &str) -> Result<(u8, u8)> {
    let (h_str, m_str) = raw
        .trim()
        .split_once(':')
        .ok_or_else(|| anyhow!("expected `HH:MM`, got `{raw}`"))?;
    let h: u8 = h_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid hour in `{raw}`"))?;
    let m: u8 = m_str
        .trim()
        .parse()
        .map_err(|_| anyhow!("invalid minute in `{raw}`"))?;
    ensure!(h < 24 && m < 60, "out-of-range time `{raw}`");
    Ok((h, m))
}

/// Parses a `daily` schedule expression (`"08:00"`, `"08:00-09:30"`, or `"anytime"`) into
/// `(five_field_cron, implicit_window_mins)`.
pub fn normalize_daily_expr(expr: &str, timing_mode: &str) -> Result<(String, Option<i64>)> {
    let trimmed = expr.trim();
    if trimmed.eq_ignore_ascii_case("anytime") || (trimmed.is_empty() && timing_mode == "anytime") {
        return Ok(("0 9 * * *".into(), Some(720)));
    }
    if let Some((start_raw, end_raw)) = trimmed.split_once('-') {
        let (sh, sm) = parse_hhmm(start_raw)?;
        let (eh, em) = parse_hhmm(end_raw)?;
        let start_total = i64::from(sh) * 60 + i64::from(sm);
        let end_total = i64::from(eh) * 60 + i64::from(em);
        let span = (end_total - start_total).rem_euclid(1440);
        ensure!(
            span > 0,
            "daily time window `{trimmed}` must have positive duration"
        );
        return Ok((format!("{sm} {sh} * * *"), Some(span)));
    }
    let (h, m) = parse_hhmm(trimmed)?;
    Ok((format!("{m} {h} * * *"), None))
}

pub fn resolve_timezone_in_conn(
    conn: &Connection,
    timezone_ref: &str,
    default_tz: &str,
) -> Result<String> {
    let trimmed = timezone_ref.trim();
    if trimmed == "@user.current" {
        if let Some(raw_json) = conn
            .query_row(
                "SELECT value_json FROM runtime_kv WHERE key = ?1",
                [KV_USER_CURRENT_TIMEZONE],
                |r| r.get::<_, String>(0),
            )
            .optional()?
            && let Ok(saved_tz) = serde_json::from_str::<String>(&raw_json)
            && TimeZone::get(saved_tz.trim()).is_ok()
        {
            return Ok(saved_tz.trim().to_owned());
        }
        TimeZone::get(default_tz.trim())
            .map_err(|_| anyhow!("invalid default IANA time zone `{default_tz}`"))?;
        return Ok(default_tz.trim().to_owned());
    }
    TimeZone::get(trimmed).map_err(|_| anyhow!("invalid IANA time zone `{trimmed}`"))?;
    Ok(trimmed.to_owned())
}

#[allow(clippy::too_many_arguments)]
pub fn compute_slot_for_params(
    job_id: &str,
    version: i64,
    schedule_kind: &str,
    schedule_expr: &str,
    timing_mode: &str,
    window_mins: i64,
    prep_lead_mins: i64,
    resolved_tz: &str,
    after_ms: i64,
    min_dispatch_ms: i64,
) -> Result<Option<ComputedScheduleSlot>> {
    let tz = TimeZone::get(resolved_tz)
        .map_err(|_| anyhow!("invalid IANA time zone `{resolved_tz}`"))?;

    let (cron_opt, implicit_window_mins) = match schedule_kind {
        "once" => {
            let target_ms = schedule_expr
                .trim()
                .parse::<i64>()
                .or_else(|_| crate::tools::parse_flexible_time_ms(schedule_expr, resolved_tz))?;
            if target_ms <= after_ms {
                return Ok(None);
            }
            (Err(target_ms), None)
        }
        "daily" => {
            let (cron_expr, win) = normalize_daily_expr(schedule_expr, timing_mode)?;
            (Ok(cron_expr), win)
        }
        "cron" => (Ok(schedule_expr.to_owned()), None),
        other => bail!("unsupported schedule_kind `{other}`"),
    };

    let effective_mode = if implicit_window_mins.is_some() && timing_mode == "natural" {
        "window"
    } else {
        timing_mode
    };

    let base_ms = match cron_opt {
        Err(once_ms) => once_ms,
        Ok(ref cron_expr) => {
            let window_span_mins = match effective_mode {
                "window" => Some(implicit_window_mins.unwrap_or(window_mins).clamp(1, 24 * 60)),
                "anytime" => Some(
                    implicit_window_mins
                        .unwrap_or(if window_mins > 0 { window_mins } else { 720 })
                        .clamp(15, 24 * 60),
                ),
                _ => None,
            };
            if let Some(span_mins) = window_span_mins {
                // Check if an active window starting within `(after_ms - span_ms ..= after_ms]`
                // still has its deterministic slot strictly in the future (`> after_ms`) so creating
                // a daily window/anytime job mid-window runs today instead of skipping to tomorrow!
                let span_ms_u64 = (span_mins as u64).saturating_mul(60_000);
                let mut probe = after_ms.saturating_sub(span_ms_u64 as i64);
                let mut found = None;
                for _ in 0..1500 {
                    let Some(cb) = validate_and_next_occurrence_ms(cron_expr, resolved_tz, probe)?
                    else {
                        return Ok(None);
                    };
                    let cand_seed = deterministic_seed(job_id, version, cb);
                    let cand_offset = if span_ms_u64 > 0 {
                        (cand_seed % span_ms_u64) as i64
                    } else {
                        0
                    };
                    if cb.saturating_add(cand_offset) > after_ms {
                        found = Some(cb);
                        break;
                    }
                    probe = cb;
                }
                match found {
                    Some(cb) => cb,
                    None => {
                        let Some(next_ms) =
                            validate_and_next_occurrence_ms(cron_expr, resolved_tz, after_ms)?
                        else {
                            return Ok(None);
                        };
                        next_ms
                    }
                }
            } else {
                let Some(next_ms) =
                    validate_and_next_occurrence_ms(cron_expr, resolved_tz, after_ms)?
                else {
                    return Ok(None);
                };
                next_ms
            }
        }
    };

    let seed = deterministic_seed(job_id, version, base_ms);
    // Only prep up to 5 minutes early when the recurrence interval is >= 15 minutes (or on initial
    // slot after creation) so high-frequency `<= 10m` crons never let `:00`/`:30` steal earlier minutes!
    let allow_early_prep =
        after_ms <= min_dispatch_ms || base_ms.saturating_sub(after_ms) >= 15 * MINUTE_MS;

    let (planned_at_ms, worker_dispatch_at_ms, deliver_not_before_ms) = match effective_mode {
        "exact" => (base_ms, base_ms, base_ms),
        "window" => {
            let span_mins = implicit_window_mins
                .unwrap_or(window_mins)
                .clamp(1, 24 * 60);
            let span_ms = (span_mins as u64).saturating_mul(60_000);
            let offset_ms = if span_ms > 0 {
                (seed % span_ms) as i64
            } else {
                0
            };
            let planned = base_ms.saturating_add(offset_ms);
            let lead_cap_ms = (prep_lead_mins.clamp(0, 5) as u64).saturating_mul(60_000);
            let prep_ms = if allow_early_prep && lead_cap_ms > 0 {
                ((seed >> 16) % (lead_cap_ms + 1)) as i64
            } else {
                0
            };
            let floor_ms = if after_ms > min_dispatch_ms {
                after_ms.saturating_add(1_000).min(planned)
            } else {
                min_dispatch_ms
            };
            let worker_at = planned.saturating_sub(prep_ms).max(floor_ms);
            (planned, worker_at, planned)
        }
        "anytime" => {
            let span_mins = implicit_window_mins
                .unwrap_or(if window_mins > 0 { window_mins } else { 720 })
                .clamp(15, 24 * 60);
            let span_ms = (span_mins as u64).saturating_mul(60_000);
            let offset_ms = (seed % span_ms) as i64;
            let planned = base_ms.saturating_add(offset_ms);
            (planned, planned.max(min_dispatch_ms), planned)
        }
        "natural" => {
            let local = Timestamp::from_millisecond(base_ms)?.to_zoned(tz);
            let on_round_boundary = local.minute() == 0 || local.minute() == 30;
            let lead_cap_mins = prep_lead_mins.clamp(0, 5);
            let prep_ms = if schedule_kind != "once"
                && allow_early_prep
                && on_round_boundary
                && lead_cap_mins > 0
            {
                let max_lead_ms = (lead_cap_mins as u64) * 60_000;
                let min_lead_ms = 30_000u64.min(max_lead_ms);
                let span = (max_lead_ms - min_lead_ms).max(1);
                (min_lead_ms + ((seed >> 8) % (span + 1))) as i64
            } else {
                0
            };
            let floor_ms = if after_ms > min_dispatch_ms {
                after_ms.saturating_add(1_000).min(base_ms)
            } else {
                min_dispatch_ms
            };
            let worker_at = base_ms.saturating_sub(prep_ms).max(floor_ms);
            // Natural human delivery feel: +20s .. +200s after planned nominal moment
            let jitter_ms = if schedule_kind == "once" {
                ((seed >> 24) % 45_000) as i64
            } else {
                20_000 + ((seed >> 24) % 180_001) as i64
            };
            let deliver_at = base_ms.saturating_add(jitter_ms);
            (base_ms, worker_at, deliver_at)
        }
        other => bail!("unsupported timing_mode `{other}`"),
    };

    Ok(Some(ComputedScheduleSlot {
        planned_at_ms,
        worker_dispatch_at_ms,
        deliver_not_before_ms,
        resolved_timezone: resolved_tz.to_owned(),
    }))
}

fn compute_job_slot(
    job: &ScheduledJobRecord,
    resolved_tz: &str,
    after_ms: i64,
    min_dispatch_ms: i64,
) -> Result<Option<ComputedScheduleSlot>> {
    compute_slot_for_params(
        &job.job_id,
        job.version,
        &job.schedule_kind,
        &job.schedule_expr,
        &job.timing_mode,
        job.window_mins,
        job.prep_lead_mins,
        resolved_tz,
        after_ms,
        min_dispatch_ms,
    )
}

fn mirror_cron_expr_for_job(job: &ScheduledJobRecord) -> Option<String> {
    match job.schedule_kind.as_str() {
        "cron" => Some(job.schedule_expr.clone()),
        "daily" => normalize_daily_expr(&job.schedule_expr, &job.timing_mode)
            .ok()
            .map(|(expr, _)| expr),
        _ => None,
    }
}

fn scheduled_update_count(
    tx: &rusqlite::Transaction<'_>,
    occurrence_id: &str,
    run_id: &str,
) -> Result<i64> {
    // Preserve counts for pre-v18 reports without guessing which rows they covered.
    let legacy: Option<String> = tx
        .query_row(
            "DELETE FROM runtime_kv WHERE key = ?1 RETURNING value_json",
            [format!("sched_track_meta:{occurrence_id}")],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(raw) = legacy
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw)
        && let Some(count) = value["appended_updates"].as_i64()
    {
        return Ok(count);
    }
    Ok(tx.query_row(
        "SELECT COUNT(*) FROM tracking_research_updates WHERE run_id = ?1",
        [run_id],
        |r| r.get(0),
    )?)
}

fn cancel_queued_occurrences_in_tx(
    tx: &rusqlite::Transaction<'_>,
    job_id: &str,
    new_status: &str,
    superseded_by: Option<&str>,
    now: i64,
) -> Result<()> {
    let queued_ids = {
        let mut stmt = tx.prepare(
            "SELECT occurrence_id FROM job_occurrences WHERE job_id = ?1 AND status = 'queued'",
        )?;
        let rows = stmt.query_map([job_id], |r| r.get::<_, String>(0))?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    for old_occ_id in queued_ids {
        tx.execute(
            "UPDATE job_occurrences
             SET status = ?2, superseded_by = COALESCE(?3, superseded_by), updated_at_ms = ?4
             WHERE occurrence_id = ?1 AND status = 'queued'",
            params![old_occ_id, new_status, superseded_by, now],
        )?;
        let wk_event = format!("{JOB_WORKER_EVENT_PREFIX}{old_occ_id}");
        tx.execute(
            "UPDATE wakeup_events
             SET status = 'done', updated_at_ms = ?2
             WHERE event_id = ?1 AND status = 'pending'",
            params![wk_event, now],
        )?;
    }
    Ok(())
}

impl Store {
    pub fn resolve_schedule_timezone(&self, timezone_ref: &str, default_tz: &str) -> Result<String> {
        let conn = self.lock();
        resolve_timezone_in_conn(&conn, timezone_ref, default_tz)
    }

    /// Updates `@user.current` symbolic timezone and recomputes future unstarted slots for all
    /// active jobs referencing `@user.current`, leaving historical occurrences untouched.
    pub fn update_user_current_timezone(&self, new_tz: &str, now: i64) -> Result<usize> {
        let clean = new_tz.trim();
        TimeZone::get(clean).map_err(|_| anyhow!("invalid IANA time zone `{clean}`"))?;
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "INSERT INTO runtime_kv (key, value_json, updated_at_ms)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value_json = excluded.value_json, updated_at_ms = excluded.updated_at_ms",
            params![KV_USER_CURRENT_TIMEZONE, serde_json::to_string(clean)?, now],
        )?;

        let jobs = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {JOB_COLS} FROM scheduled_jobs
                 WHERE timezone_ref = '@user.current' AND status = 'active' AND enabled = 1"
            ))?;
            let rows = stmt.query_map([], read_job)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut recomputed = 0usize;
        for job in jobs {
            // A dispatched one-shot owns its original instant. Recomputing it
            // would either discard it or create a second reminder after travel.
            if job.schedule_kind == "once" && job.next_planned_at_ms.is_none() {
                continue;
            }
            if job.schedule_kind != "once" {
                cancel_queued_occurrences_in_tx(&tx, &job.job_id, "cancelled", None, now)?;
            }
            let next_slot = compute_job_slot(&job, clean, now, now)?;
            tx.execute(
                "UPDATE scheduled_jobs
                 SET next_planned_at_ms = ?2,
                     next_worker_at_ms = ?3,
                     next_deliver_at_ms = ?4,
                     next_resolved_tz = ?5,
                     updated_at_ms = ?6
                 WHERE job_id = ?1",
                params![
                    job.job_id,
                    next_slot.as_ref().map(|s| s.planned_at_ms),
                    next_slot.as_ref().map(|s| s.worker_dispatch_at_ms),
                    next_slot.as_ref().map(|s| s.deliver_not_before_ms),
                    clean,
                    now,
                ],
            )?;
            if mirror_cron_expr_for_job(&job).is_some() {
                tx.execute(
                    "UPDATE scheduled_cron_tasks SET timezone = ?2, updated_at_ms = ?3 WHERE task_id = ?1",
                    params![job.job_id, clean, now],
                )?;
            }
            recomputed += 1;
        }
        tx.commit()?;
        Ok(recomputed)
    }

    pub fn create_scheduled_job(
        &self,
        job: &ScheduledJobRecord,
        default_tz: &str,
    ) -> Result<ScheduledJobRecord> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        if let Some(existing) = tx
            .query_row(
                &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
                [&job.job_id],
                read_job,
            )
            .optional()?
        {
            let identical = existing.status == "active"
                && existing.enabled == job.enabled
                && existing.schedule_kind == job.schedule_kind
                && existing.schedule_expr == job.schedule_expr
                && existing.timezone_ref == job.timezone_ref
                && existing.timing_mode == job.timing_mode
                && existing.body == job.body
                && existing.target_channel == job.target_channel
                && existing.target_chat_id == job.target_chat_id
                && existing.tracked_item_id == job.tracked_item_id;
            if identical {
                return Ok(existing);
            }
            bail!(
                "scheduled job `{}` already exists with different parameters or status `{}`",
                job.job_id,
                existing.status
            );
        }

        if let Some(item_id) = job.tracked_item_id.as_deref().filter(|s| !s.is_empty()) {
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

        let resolved_tz = resolve_timezone_in_conn(&tx, &job.timezone_ref, default_tz)?;
        let slot = if job.enabled && job.status == "active" {
            compute_job_slot(job, &resolved_tz, job.created_at_ms, job.created_at_ms)?
        } else {
            None
        };
        if job.schedule_kind == "once" && job.enabled && job.status == "active" {
            ensure!(
                slot.is_some(),
                "one-shot `at` timestamp for `{}` must be in the future",
                job.job_id
            );
        }

        tx.execute(
            "INSERT INTO scheduled_jobs (
                job_id, version, title, body, owner, schedule_kind, schedule_expr,
                timezone_ref, timing_mode, window_mins, prep_lead_mins, missed_policy,
                grace_mins, target_channel, target_chat_id, tracked_item_id, enabled,
                status, status_reason, timeout_secs, max_retries, next_planned_at_ms,
                next_worker_at_ms, next_deliver_at_ms, next_resolved_tz, created_at_ms, updated_at_ms
            ) VALUES (
                ?1, ?2, ?3, ?4, ?5, ?6, ?7,
                ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20, ?21, ?22,
                ?23, ?24, ?25, ?26, ?27
            )",
            params![
                job.job_id,
                job.version.max(1),
                job.title,
                job.body,
                job.owner,
                job.schedule_kind,
                job.schedule_expr,
                job.timezone_ref,
                job.timing_mode,
                job.window_mins,
                job.prep_lead_mins,
                job.missed_policy,
                job.grace_mins,
                job.target_channel,
                job.target_chat_id,
                job.tracked_item_id,
                i64::from(job.enabled),
                job.status,
                job.status_reason,
                job.timeout_secs.max(10),
                job.max_retries.max(1),
                slot.as_ref().map(|s| s.planned_at_ms),
                slot.as_ref().map(|s| s.worker_dispatch_at_ms),
                slot.as_ref().map(|s| s.deliver_not_before_ms),
                Some(resolved_tz.as_str()),
                job.created_at_ms,
                job.updated_at_ms,
            ],
        )?;

        // Mirror recurring cron/daily jobs to `scheduled_cron_tasks` for full v0.3 compatibility
        if let Some(cron_expr) = mirror_cron_expr_for_job(job) {
            let legacy_status = if job.status == "cancelled" {
                "cancelled"
            } else {
                "active"
            };
            tx.execute(
                "INSERT OR REPLACE INTO scheduled_cron_tasks (
                    task_id, title, cron_expr, timezone, prompt, target_channel,
                    target_chat_id, tracked_item_id, status, cancel_reason, created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    job.job_id,
                    job.title,
                    cron_expr,
                    resolved_tz,
                    job.body,
                    job.target_channel,
                    job.target_chat_id,
                    job.tracked_item_id,
                    legacy_status,
                    job.status_reason,
                    job.created_at_ms,
                    job.updated_at_ms,
                ],
            )?;
        }

        if let Some(item_id) = job.tracked_item_id.as_deref().filter(|s| !s.is_empty()) {
            let sub_id = format!("sub_cron_{item_id}_{}", job.job_id);
            tx.execute(
                "INSERT OR REPLACE INTO tracked_item_subscriptions (
                    sub_id, item_id, kind, target_name, source_filter, conversation_filter,
                    keywords_json, active, created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, 'cron', ?3, NULL, NULL, '[]', 1, ?4, ?4)",
                params![sub_id, item_id, job.job_id, job.created_at_ms],
            )?;
        }

        let saved = tx.query_row(
            &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
            [&job.job_id],
            read_job,
        )?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn update_scheduled_job(
        &self,
        job_id: &str,
        patch: &ScheduleJobPatch,
        default_tz: &str,
        now: i64,
    ) -> Result<ScheduledJobRecord> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut current = tx
            .query_row(
                &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
                [job_id],
                read_job,
            )
            .optional()?
            .ok_or_else(|| anyhow!("scheduled job `{job_id}` not found"))?;
        ensure!(
            current.status != "cancelled",
            "scheduled job `{job_id}` is cancelled and cannot be edited"
        );

        if let Some(ref title) = patch.title {
            current.title = title.clone();
        }
        if let Some(ref body) = patch.body {
            current.body = body.clone();
        }
        if let Some(ref kind) = patch.schedule_kind {
            current.schedule_kind = kind.clone();
        }
        if let Some(ref expr) = patch.schedule_expr {
            current.schedule_expr = expr.clone();
        }
        if let Some(ref tz_ref) = patch.timezone_ref {
            current.timezone_ref = tz_ref.clone();
        }
        if let Some(ref timing) = patch.timing_mode {
            current.timing_mode = timing.clone();
        }
        if let Some(w) = patch.window_mins {
            current.window_mins = w.max(0);
        }
        if let Some(p) = patch.prep_lead_mins {
            current.prep_lead_mins = p.clamp(0, 15);
        }
        if let Some(ref mp) = patch.missed_policy {
            current.missed_policy = mp.clone();
        }
        if let Some(gm) = patch.grace_mins {
            current.grace_mins = gm.max(1);
        }
        if let Some(to) = patch.timeout_secs {
            current.timeout_secs = to.max(10);
        }
        if let Some(mr) = patch.max_retries {
            current.max_retries = mr.max(1);
        }
        if let Some(en) = patch.enabled {
            current.enabled = en;
            current.status = if en { "active".into() } else { "paused".into() };
        } else if current.status == "completed" {
            // Editing a completed one-shot job reactivates it for the new target time
            current.status = "active".into();
            current.enabled = true;
        }
        current.version += 1;
        current.updated_at_ms = now;

        let resolved_tz = resolve_timezone_in_conn(&tx, &current.timezone_ref, default_tz)?;
        cancel_queued_occurrences_in_tx(&tx, job_id, "cancelled", None, now)?;
        // Invalidate in-flight work and pending selections in the same transaction
        // as the version change, including selectors currently awaiting a model.
        tx.execute(
            "UPDATE job_worker_reports
             SET delivery_status = 'aborted', decision = 'skip',
                 decision_reason = 'job edited or paused', defer_until_ms = NULL,
                 defer_condition = NULL, decided_at_ms = ?2, updated_at_ms = ?2
             WHERE job_id = ?1 AND delivery_status IN ('pending_selection', 'deferred')",
            params![job_id, now],
        )?;
        tx.execute(
            "UPDATE job_occurrences
             SET status = 'cancelled', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
             WHERE job_id = ?1 AND status IN ('running', 'report_ready')",
            params![job_id, now],
        )?;
        tx.execute(
            "UPDATE wakeup_events SET status = 'done', updated_at_ms = ?2
             WHERE status = 'pending' AND event_id IN (
                 SELECT ?3 || occurrence_id FROM job_occurrences
                 WHERE job_id = ?1 AND status = 'cancelled'
             )",
            params![job_id, now, JOB_DELIVERY_EVENT_PREFIX],
        )?;
        let slot = if current.enabled && current.status == "active" {
            let computed = compute_job_slot(&current, &resolved_tz, now, now)?;
            if current.schedule_kind == "once" {
                ensure!(
                    computed.is_some(),
                    "updated one-shot `at` timestamp must be in the future"
                );
            }
            computed
        } else {
            None
        };

        tx.execute(
            "UPDATE scheduled_jobs
             SET version = ?2, title = ?3, body = ?4, schedule_kind = ?5, schedule_expr = ?6,
                 timezone_ref = ?7, timing_mode = ?8, window_mins = ?9, prep_lead_mins = ?10,
                 missed_policy = ?11, grace_mins = ?12, enabled = ?13, status = ?14,
                 timeout_secs = ?15, max_retries = ?16, next_planned_at_ms = ?17,
                 next_worker_at_ms = ?18, next_deliver_at_ms = ?19, next_resolved_tz = ?20,
                 updated_at_ms = ?21
             WHERE job_id = ?1",
            params![
                job_id,
                current.version,
                current.title,
                current.body,
                current.schedule_kind,
                current.schedule_expr,
                current.timezone_ref,
                current.timing_mode,
                current.window_mins,
                current.prep_lead_mins,
                current.missed_policy,
                current.grace_mins,
                i64::from(current.enabled),
                current.status,
                current.timeout_secs,
                current.max_retries,
                slot.as_ref().map(|s| s.planned_at_ms),
                slot.as_ref().map(|s| s.worker_dispatch_at_ms),
                slot.as_ref().map(|s| s.deliver_not_before_ms),
                resolved_tz,
                now,
            ],
        )?;

        if let Some(cron_expr) = mirror_cron_expr_for_job(&current) {
            let legacy_status = if current.status == "cancelled" {
                "cancelled"
            } else {
                "active"
            };
            let legacy_cancel_reason = if legacy_status == "cancelled" {
                current.status_reason.as_deref()
            } else {
                None
            };
            tx.execute(
                "INSERT OR REPLACE INTO scheduled_cron_tasks (
                    task_id, title, cron_expr, timezone, prompt, target_channel,
                    target_chat_id, tracked_item_id, status, cancel_reason, created_at_ms, updated_at_ms
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12)",
                params![
                    job_id,
                    current.title,
                    cron_expr,
                    resolved_tz,
                    current.body,
                    current.target_channel,
                    current.target_chat_id,
                    current.tracked_item_id,
                    legacy_status,
                    legacy_cancel_reason,
                    current.created_at_ms,
                    now,
                ],
            )?;
        } else {
            tx.execute(
                "UPDATE scheduled_cron_tasks
                 SET status = 'cancelled', cancel_reason = 'converted to one-shot job', updated_at_ms = ?2
                 WHERE task_id = ?1 AND status = 'active'",
                params![job_id, now],
            )?;
        }

        let saved = tx.query_row(
            &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
            [job_id],
            read_job,
        )?;
        tx.commit()?;
        Ok(saved)
    }

    pub fn cancel_scheduled_job(
        &self,
        job_id: &str,
        reason: Option<&str>,
        now: i64,
    ) -> Result<Option<ScheduledJobRecord>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(existing) = tx
            .query_row(
                &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
                [job_id],
                read_job,
            )
            .optional()?
        else {
            return Ok(None);
        };
        if existing.status != "cancelled" {
            tx.execute(
                "UPDATE scheduled_jobs
                 SET version = version + 1,
                     enabled = 0,
                     status = 'cancelled',
                     status_reason = COALESCE(?2, status_reason),
                     next_planned_at_ms = NULL,
                     next_worker_at_ms = NULL,
                     next_deliver_at_ms = NULL,
                     updated_at_ms = ?3
                 WHERE job_id = ?1",
                params![job_id, reason, now],
            )?;
            cancel_queued_occurrences_in_tx(&tx, job_id, "cancelled", None, now)?;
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
                params![job_id, reason, now],
            )?;
            tx.execute(
                "UPDATE job_occurrences
                 SET status = 'cancelled', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
                 WHERE job_id = ?1 AND status IN ('running', 'report_ready')",
                params![job_id, now],
            )?;
            tx.execute(
                "UPDATE scheduled_cron_tasks
                 SET status = 'cancelled',
                     cancel_reason = COALESCE(?2, cancel_reason),
                     updated_at_ms = ?3
                 WHERE task_id = ?1 AND status = 'active'",
                params![job_id, reason, now],
            )?;
            let prefix_lo = format!("cron:{job_id}:");
            let prefix_hi = format!("cron:{job_id};");
            let jw_lo = format!("{JOB_WORKER_EVENT_PREFIX}occ:{job_id}:");
            let jw_hi = format!("{JOB_WORKER_EVENT_PREFIX}occ:{job_id};");
            let jd_lo = format!("{JOB_DELIVERY_EVENT_PREFIX}occ:{job_id}:");
            let jd_hi = format!("{JOB_DELIVERY_EVENT_PREFIX}occ:{job_id};");
            tx.execute(
                "UPDATE wakeup_events
                 SET status = 'done', updated_at_ms = ?7
                 WHERE status = 'pending'
                   AND (
                     (event_id >= ?1 AND event_id < ?2)
                     OR (event_id >= ?3 AND event_id < ?4)
                     OR (event_id >= ?5 AND event_id < ?6)
                   )",
                params![prefix_lo, prefix_hi, jw_lo, jw_hi, jd_lo, jd_hi, now],
            )?;
            tx.execute(
                "UPDATE tracked_item_subscriptions
                 SET active = 0, updated_at_ms = ?2
                 WHERE kind = 'cron' AND target_name = ?1",
                params![job_id, now],
            )?;
        }
        let updated = tx
            .query_row(
                &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
                [job_id],
                read_job,
            )
            .optional()?;
        tx.commit()?;
        Ok(updated)
    }

    pub fn get_scheduled_job(&self, job_id: &str) -> Result<Option<ScheduledJobRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
                [job_id],
                read_job,
            )
            .optional()?)
    }

    pub fn list_scheduled_jobs(
        &self,
        include_inactive: bool,
        tracked_item_id: Option<&str>,
    ) -> Result<Vec<ScheduledJobRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {JOB_COLS} FROM scheduled_jobs
             WHERE (?1 = 1 OR (status = 'active' AND enabled = 1))
               AND (?2 IS NULL OR tracked_item_id = ?2)
             ORDER BY created_at_ms ASC"
        ))?;
        let rows = stmt.query_map(
            params![i64::from(include_inactive), tracked_item_id],
            read_job,
        )?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_job_occurrence(&self, occurrence_id: &str) -> Result<Option<JobOccurrenceRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {OCC_COLS} FROM job_occurrences WHERE occurrence_id = ?1"),
                [occurrence_id],
                read_occurrence,
            )
            .optional()?)
    }

    pub fn list_job_occurrences(
        &self,
        job_id: &str,
        limit: usize,
    ) -> Result<Vec<JobOccurrenceRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {OCC_COLS} FROM job_occurrences
             WHERE job_id = ?1
             ORDER BY planned_at_ms DESC, created_at_ms DESC
             LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![job_id, limit as i64], read_occurrence)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn get_job_worker_report(
        &self,
        occurrence_id: &str,
    ) -> Result<Option<JobWorkerReportRecord>> {
        Ok(self
            .lock()
            .query_row(
                &format!("SELECT {REPORT_COLS} FROM job_worker_reports WHERE occurrence_id = ?1"),
                [occurrence_id],
                read_report,
            )
            .optional()?)
    }

    pub fn list_job_worker_reports(
        &self,
        job_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<JobWorkerReportRecord>> {
        let conn = self.lock();
        let mut stmt = conn.prepare(&format!(
            "SELECT {REPORT_COLS} FROM job_worker_reports
             WHERE (?1 IS NULL OR job_id = ?1)
             ORDER BY created_at_ms DESC
             LIMIT ?2"
        ))?;
        let rows = stmt.query_map(params![job_id, limit as i64], read_report)?;
        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
    }

    pub fn scheduled_worker_max_retries(&self, occurrence_id: &str) -> Result<Option<i64>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT j.max_retries
                 FROM job_occurrences AS o
                 JOIN scheduled_jobs AS j ON j.job_id = o.job_id
                 WHERE o.occurrence_id = ?1",
                [occurrence_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?)
    }

    pub fn scheduled_report_defer_until(&self, occurrence_id: &str) -> Result<Option<i64>> {
        Ok(self
            .lock()
            .query_row(
                "SELECT defer_until_ms FROM job_worker_reports
                 WHERE occurrence_id = ?1 AND delivery_status = 'deferred'",
                [occurrence_id],
                |r| r.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten())
    }

    /// Scans active `scheduled_jobs` at `now` (supports real wall clock or simulated test clocks),
    /// generating due `job_occurrences`, superseding unstarted older occurrences on backlog,
    /// enforcing `missed_policy`, advancing `next_*` timestamps, and enqueuing `job_worker` wakeups.
    pub fn enqueue_due_scheduled_jobs(
        &self,
        default_tz: &str,
        static_ids: &HashSet<&str>,
        now: i64,
    ) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let jobs = {
            let mut stmt = tx.prepare(&format!(
                "SELECT {JOB_COLS} FROM scheduled_jobs
                 WHERE status = 'active' AND enabled = 1
                 ORDER BY created_at_ms ASC"
            ))?;
            let rows = stmt.query_map([], read_job)?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        let mut enqueued = 0usize;

        for job in jobs {
            if static_ids.contains(job.job_id.as_str()) {
                continue;
            }
            if let Some(item_id) = job.tracked_item_id.as_deref().filter(|s| !s.is_empty()) {
                let active: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tracked_items WHERE item_id = ?1 AND status = 'active')",
                    [item_id],
                    |r| r.get(0),
                )?;
                if !active {
                    continue;
                }
            }
            let Ok(resolved_tz) = resolve_timezone_in_conn(&tx, &job.timezone_ref, default_tz)
            else {
                continue;
            };

            // Honor legacy tests that backdate `scheduled_cron_tasks.created_at_ms` directly via SQL.
            let legacy_created: Option<i64> = tx
                .query_row(
                    "SELECT created_at_ms FROM scheduled_cron_tasks WHERE task_id = ?1",
                    [&job.job_id],
                    |r| r.get(0),
                )
                .optional()?;
            let effective_created_ms = legacy_created
                .map_or(job.created_at_ms, |lc| lc.min(job.created_at_ms));

            let mut current_slot = match (
                job.next_planned_at_ms,
                job.next_worker_at_ms,
                job.next_deliver_at_ms,
            ) {
                (Some(p), Some(w), Some(d)) if now >= job.created_at_ms => {
                    Some(ComputedScheduleSlot {
                        planned_at_ms: p,
                        worker_dispatch_at_ms: w,
                        deliver_not_before_ms: d,
                        resolved_timezone: job
                            .next_resolved_tz
                            .clone()
                            .unwrap_or_else(|| resolved_tz.clone()),
                    })
                }
                _ => {
                    let seed_after = if job.missed_policy == "skip" && job.schedule_kind != "once" {
                        (now.div_euclid(MINUTE_MS) * MINUTE_MS - 1).max(effective_created_ms)
                    } else {
                        effective_created_ms
                    };
                    compute_job_slot(&job, &resolved_tz, seed_after, effective_created_ms)?
                }
            };

            let Some(first_slot) = current_slot.take() else {
                continue;
            };

            if first_slot.worker_dispatch_at_ms > now {
                if job.next_planned_at_ms != Some(first_slot.planned_at_ms) {
                    tx.execute(
                        "UPDATE scheduled_jobs
                         SET next_planned_at_ms = ?2, next_worker_at_ms = ?3,
                             next_deliver_at_ms = ?4, next_resolved_tz = ?5
                         WHERE job_id = ?1",
                        params![
                            job.job_id,
                            first_slot.planned_at_ms,
                            first_slot.worker_dispatch_at_ms,
                            first_slot.deliver_not_before_ms,
                            first_slot.resolved_timezone,
                        ],
                    )?;
                }
                continue;
            }

            if job.schedule_kind == "once" {
                let occ_id = occurrence_id_for(&job.job_id, first_slot.planned_at_ms);
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM job_occurrences WHERE occurrence_id = ?1)",
                    [&occ_id],
                    |r| r.get(0),
                )?;
                if !exists {
                    let grace_deadline = first_slot
                        .planned_at_ms
                        .saturating_add(job.grace_mins.max(1).saturating_mul(MINUTE_MS));
                    if matches!(job.missed_policy.as_str(), "grace" | "skip")
                        && now > grace_deadline
                    {
                        tx.execute(
                            "INSERT INTO job_occurrences (
                                occurrence_id, job_id, job_version, resolved_timezone, planned_at_ms,
                                worker_dispatch_at_ms, deliver_not_before_ms, status, superseded_by,
                                claim_token, claim_until_ms, attempts, last_error, created_at_ms, updated_at_ms
                            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'expired', NULL, NULL, 0, 0, 'missed grace window', ?8, ?8)",
                            params![
                                occ_id,
                                job.job_id,
                                job.version,
                                first_slot.resolved_timezone,
                                first_slot.planned_at_ms,
                                first_slot.worker_dispatch_at_ms,
                                first_slot.deliver_not_before_ms,
                                now,
                            ],
                        )?;
                        tx.execute(
                            "UPDATE scheduled_jobs
                             SET status = 'completed', status_reason = 'expired after missed grace window',
                                 next_planned_at_ms = NULL, next_worker_at_ms = NULL, next_deliver_at_ms = NULL,
                                 updated_at_ms = ?2
                             WHERE job_id = ?1",
                            params![job.job_id, now],
                        )?;
                        continue;
                    }
                    tx.execute(
                        "INSERT INTO job_occurrences (
                            occurrence_id, job_id, job_version, resolved_timezone, planned_at_ms,
                            worker_dispatch_at_ms, deliver_not_before_ms, status, superseded_by,
                            claim_token, claim_until_ms, attempts, last_error, created_at_ms, updated_at_ms
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', NULL, NULL, 0, 0, NULL, ?8, ?8)",
                        params![
                            occ_id,
                            job.job_id,
                            job.version,
                            first_slot.resolved_timezone,
                            first_slot.planned_at_ms,
                            first_slot.worker_dispatch_at_ms,
                            first_slot.deliver_not_before_ms,
                            now,
                        ],
                    )?;
                    let wk_id = format!("{JOB_WORKER_EVENT_PREFIX}{occ_id}");
                    let inserted = tx.execute(
                        "INSERT INTO wakeup_events (
                            event_id, source_kind, priority, channel, chat_id, coalesce_key,
                            respect_quiet, payload_json, status, claim_token, claim_until_ms,
                            attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                        ) VALUES (?1, 'timer_task', ?2, ?3, ?4, NULL, 0, ?5, 'pending', NULL, 0, 0, ?6, NULL, ?7, ?7)
                        ON CONFLICT(event_id) DO NOTHING",
                        params![
                            wk_id,
                            PRIORITY_TIMER_TASK,
                            job.target_channel,
                            job.target_chat_id,
                            serde_json::json!({
                                "occurrence_id": occ_id,
                                "job_id": job.job_id,
                            })
                            .to_string(),
                            first_slot.worker_dispatch_at_ms,
                            now,
                        ],
                    )?;
                    enqueued += usize::from(inserted > 0);
                }
                tx.execute(
                    "UPDATE scheduled_jobs
                     SET next_planned_at_ms = NULL, next_worker_at_ms = NULL, next_deliver_at_ms = NULL,
                         updated_at_ms = ?2
                     WHERE job_id = ?1",
                    params![job.job_id, now],
                )?;
                continue;
            }

            // Recurring (`cron` / `daily`): fast-forward across offline gaps of any length (from a few
            // hours on `* * * * *` up to multi-year gaps on monthly/leap-day crons) using descending
            // horizons so the remaining linear walk to `<= now` never exceeds `512` iterations.
            let mut latest_due = first_slot;
            for horizon_ms in [
                3 * 3_600_000,      // 3 hours (<= 180 1-minute slots)
                2 * DAY_MS,         // 2 days (daily / window jobs)
                35 * DAY_MS,        // 35 days (weekly / monthly jobs)
                400 * DAY_MS,       // 400 days (annual jobs)
                5 * 366 * DAY_MS,   // 5 years (Feb 29 leap-day jobs)
            ] {
                if now.saturating_sub(latest_due.planned_at_ms) > horizon_ms {
                    let jump_after = now.saturating_sub(horizon_ms).max(effective_created_ms);
                    if let Some(jumped) =
                        compute_job_slot(&job, &resolved_tz, jump_after, effective_created_ms)?
                        && jumped.worker_dispatch_at_ms <= now
                        && jumped.planned_at_ms > latest_due.planned_at_ms
                    {
                        latest_due = jumped;
                        break;
                    }
                }
            }
            let mut next_future: Option<ComputedScheduleSlot> = None;
            for _ in 0..512 {
                let Some(candidate) = compute_job_slot(
                    &job,
                    &resolved_tz,
                    latest_due.planned_at_ms,
                    effective_created_ms,
                )?
                else {
                    next_future = None;
                    break;
                };
                if candidate.worker_dispatch_at_ms <= now {
                    latest_due = candidate;
                } else {
                    next_future = Some(candidate);
                    break;
                }
            }
            if next_future.is_none() {
                next_future = compute_job_slot(
                    &job,
                    &resolved_tz,
                    now.max(latest_due.planned_at_ms),
                    effective_created_ms,
                )?;
            }

            let now_minute_ms = now.div_euclid(MINUTE_MS) * MINUTE_MS;
            let should_fire = match job.missed_policy.as_str() {
                "skip" => {
                    if job.timing_mode == "exact" && job.schedule_kind == "cron" {
                        // Exact parity with v0.3 minute-matching cron
                        latest_due.planned_at_ms == now_minute_ms && {
                            if let (Ok(c), Ok(tz)) = (
                                parse_five_field_cron(&job.schedule_expr, &job.job_id),
                                TimeZone::get(&resolved_tz),
                            ) {
                                Timestamp::from_millisecond(now_minute_ms)
                                    .ok()
                                    .and_then(|ts| cron_matches_at(&c, &tz, ts).ok())
                                    .unwrap_or(false)
                            } else {
                                false
                            }
                        }
                    } else {
                        now.saturating_sub(latest_due.worker_dispatch_at_ms) < MINUTE_MS
                    }
                }
                "grace" => {
                    now <= latest_due
                        .planned_at_ms
                        .saturating_add(job.grace_mins.max(1).saturating_mul(MINUTE_MS))
                }
                _ => {
                    // `catch_up_latest`: run at most the latest missed occurrence within 24h validity
                    now.saturating_sub(latest_due.planned_at_ms) <= DAY_MS
                }
            };

            if should_fire {
                let occ_id = occurrence_id_for(&job.job_id, latest_due.planned_at_ms);
                let already_exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM job_occurrences WHERE occurrence_id = ?1)",
                    [&occ_id],
                    |r| r.get(0),
                )?;
                if !already_exists {
                    // Supersede any older queued (unstarted) occurrence for this recurring job
                    cancel_queued_occurrences_in_tx(
                        &tx,
                        &job.job_id,
                        "superseded",
                        Some(&occ_id),
                        now,
                    )?;
                    tx.execute(
                        "INSERT INTO job_occurrences (
                            occurrence_id, job_id, job_version, resolved_timezone, planned_at_ms,
                            worker_dispatch_at_ms, deliver_not_before_ms, status, superseded_by,
                            claim_token, claim_until_ms, attempts, last_error, created_at_ms, updated_at_ms
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'queued', NULL, NULL, 0, 0, NULL, ?8, ?8)",
                        params![
                            occ_id,
                            job.job_id,
                            job.version,
                            latest_due.resolved_timezone,
                            latest_due.planned_at_ms,
                            latest_due.worker_dispatch_at_ms,
                            latest_due.deliver_not_before_ms,
                            now,
                        ],
                    )?;
                    let wk_id = format!("{JOB_WORKER_EVENT_PREFIX}{occ_id}");
                    let inserted = tx.execute(
                        "INSERT INTO wakeup_events (
                            event_id, source_kind, priority, channel, chat_id, coalesce_key,
                            respect_quiet, payload_json, status, claim_token, claim_until_ms,
                            attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                        ) VALUES (?1, 'timer_task', ?2, ?3, ?4, NULL, 0, ?5, 'pending', NULL, 0, 0, ?6, NULL, ?7, ?7)
                        ON CONFLICT(event_id) DO NOTHING",
                        params![
                            wk_id,
                            PRIORITY_TIMER_TASK,
                            job.target_channel,
                            job.target_chat_id,
                            serde_json::json!({
                                "occurrence_id": occ_id,
                                "job_id": job.job_id,
                            })
                            .to_string(),
                            latest_due.worker_dispatch_at_ms,
                            now,
                        ],
                    )?;
                    enqueued += usize::from(inserted > 0);
                }
            } else if job.missed_policy == "grace" {
                let occ_id = occurrence_id_for(&job.job_id, latest_due.planned_at_ms);
                tx.execute(
                    "INSERT OR IGNORE INTO job_occurrences (
                        occurrence_id, job_id, job_version, resolved_timezone, planned_at_ms,
                        worker_dispatch_at_ms, deliver_not_before_ms, status, superseded_by,
                        claim_token, claim_until_ms, attempts, last_error, created_at_ms, updated_at_ms
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'expired', NULL, NULL, 0, 0, 'missed grace window', ?8, ?8)",
                    params![
                        occ_id,
                        job.job_id,
                        job.version,
                        latest_due.resolved_timezone,
                        latest_due.planned_at_ms,
                        latest_due.worker_dispatch_at_ms,
                        latest_due.deliver_not_before_ms,
                        now,
                    ],
                )?;
            }

            tx.execute(
                "UPDATE scheduled_jobs
                 SET next_planned_at_ms = ?2,
                     next_worker_at_ms = ?3,
                     next_deliver_at_ms = ?4,
                     next_resolved_tz = ?5,
                     updated_at_ms = ?6
                 WHERE job_id = ?1",
                params![
                    job.job_id,
                    next_future.as_ref().map(|s| s.planned_at_ms),
                    next_future.as_ref().map(|s| s.worker_dispatch_at_ms),
                    next_future.as_ref().map(|s| s.deliver_not_before_ms),
                    next_future
                        .as_ref()
                        .map(|s| s.resolved_timezone.as_str())
                        .or(Some(resolved_tz.as_str())),
                    now,
                ],
            )?;
        }

        tx.commit()?;
        if enqueued > 0 {
            self.wakeup_notify.notify_waiters();
        }
        Ok(enqueued)
    }

    /// Recovers interrupted occurrences and pending/deferred worker reports on daemon startup so
    /// reports generated before a crash or VM replacement resume directly at MainAgent delivery!
    pub fn recover_scheduled_occurrences_and_reports(&self, now: i64) -> Result<usize> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let mut recovered = 0usize;

        // 1. Reclaim stale `'running'` occurrences whose worker didn't submit a report yet
        let running_occs = {
            let mut stmt = tx.prepare(
                "SELECT o.occurrence_id, o.job_id, o.worker_dispatch_at_ms, j.target_channel, j.target_chat_id
                 FROM job_occurrences AS o
                 JOIN scheduled_jobs AS j ON j.job_id = o.job_id
                 WHERE o.status IN ('queued', 'running')
                   AND j.status = 'active' AND j.enabled = 1",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        for (occ_id, job_id, worker_at, ch, cid) in running_occs {
            let has_report: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM job_worker_reports WHERE occurrence_id = ?1)",
                [&occ_id],
                |r| r.get(0),
            )?;
            if has_report {
                tx.execute(
                    "UPDATE job_occurrences SET status = 'report_ready', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2 WHERE occurrence_id = ?1",
                    params![occ_id, now],
                )?;
            } else {
                tx.execute(
                    "UPDATE job_occurrences SET status = 'queued', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2 WHERE occurrence_id = ?1 AND status = 'running'",
                    params![occ_id, now],
                )?;
                let wk_id = format!("{JOB_WORKER_EVENT_PREFIX}{occ_id}");
                let changed = tx.execute(
                    "INSERT INTO wakeup_events (
                        event_id, source_kind, priority, channel, chat_id, coalesce_key,
                        respect_quiet, payload_json, status, claim_token, claim_until_ms,
                        attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                    ) VALUES (?1, 'timer_task', ?2, ?3, ?4, NULL, 0, ?5, 'pending', NULL, 0, 0, ?6, NULL, ?7, ?7)
                    ON CONFLICT(event_id) DO UPDATE SET
                        status = 'pending',
                        claim_token = NULL,
                        claim_until_ms = 0,
                        available_at_ms = excluded.available_at_ms,
                        updated_at_ms = excluded.updated_at_ms
                    WHERE wakeup_events.status != 'pending'",
                    params![
                        wk_id,
                        PRIORITY_TIMER_TASK,
                        ch,
                        cid,
                        serde_json::json!({ "occurrence_id": occ_id, "job_id": job_id }).to_string(),
                        worker_at,
                        now,
                    ],
                )?;
                recovered += usize::from(changed > 0);
            }
        }

        // 2. Ensure every `'pending_selection'` or `'deferred'` worker report has an active `job_delivery` wakeup
        let pending_reports = {
            let mut stmt = tx.prepare(
                "SELECT r.occurrence_id, r.job_id, r.defer_until_ms, o.deliver_not_before_ms, j.target_channel, j.target_chat_id
                 FROM job_worker_reports AS r
                 JOIN job_occurrences AS o ON o.occurrence_id = r.occurrence_id
                 JOIN scheduled_jobs AS j ON j.job_id = r.job_id
                 WHERE r.delivery_status IN ('pending_selection', 'deferred')
                   AND j.status != 'cancelled'",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                    r.get::<_, i64>(3)?,
                    r.get::<_, Option<String>>(4)?,
                    r.get::<_, Option<String>>(5)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };

        for (occ_id, job_id, defer_until, deliver_not_before, ch, cid) in pending_reports {
            let avail = defer_until
                .unwrap_or(deliver_not_before)
                .max(deliver_not_before);
            let deliv_ev_id = format!("{JOB_DELIVERY_EVENT_PREFIX}{occ_id}");
            let changed = tx.execute(
                "INSERT INTO wakeup_events (
                    event_id, source_kind, priority, channel, chat_id, coalesce_key,
                    respect_quiet, payload_json, status, claim_token, claim_until_ms,
                    attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                ) VALUES (?1, 'worker_handoff', ?2, ?3, ?4, NULL, 0, ?5, 'pending', NULL, 0, 0, ?6, NULL, ?7, ?7)
                ON CONFLICT(event_id) DO UPDATE SET
                    status = 'pending',
                    claim_token = NULL,
                    claim_until_ms = 0,
                    available_at_ms = excluded.available_at_ms,
                    updated_at_ms = excluded.updated_at_ms
                WHERE wakeup_events.status != 'pending'
                   OR wakeup_events.available_at_ms < excluded.available_at_ms",
                params![
                    deliv_ev_id,
                    PRIORITY_WORKER_HANDOFF,
                    ch,
                    cid,
                    serde_json::json!({ "occurrence_id": occ_id, "job_id": job_id }).to_string(),
                    avail,
                    now,
                ],
            )?;
            recovered += usize::from(changed > 0);
        }

        // 4) Any `notified` report whose `outbound_deliveries` row is still `pending` needs an active `outbox_delivery` wakeup
        let pending_sched_outboxes: Vec<String> = {
            let mut stmt = tx.prepare(
                "SELECT delivery_id FROM outbound_deliveries
                 WHERE status = 'pending'
                   AND (delivery_id LIKE 'outbox_sched:%' OR delivery_id LIKE 'outbox_proact:%')",
            )?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for delivery_id in pending_sched_outboxes {
            let outbox_ev = NewWakeupEvent::outbox_delivery(&delivery_id, Some(0));
            let changed = tx.execute(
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
                    updated_at_ms = excluded.updated_at_ms
                WHERE wakeup_events.status != 'pending'",
                params![
                    outbox_ev.event_id,
                    PRIORITY_OUTBOX,
                    outbox_ev.payload_json,
                    now,
                ],
            )?;
            recovered += usize::from(changed > 0);
        }

        // 5) Ensure every `'pending_selection'` or `'deferred'` proactivity_reports row has an active `proactivity_delivery` wakeup
        let pending_proactivity = {
            let mut stmt = tx.prepare(
                "SELECT report_id, defer_until_ms, urgent, target_channel, target_chat_id
                 FROM proactivity_reports
                 WHERE delivery_status IN ('pending_selection', 'deferred')",
            )?;
            let rows = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, i64>(2)? != 0,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<String>>(4)?,
                ))
            })?;
            rows.collect::<rusqlite::Result<Vec<_>>>()?
        };
        for (report_id, defer_until, urgent, ch, cid) in pending_proactivity {
            let avail = defer_until.unwrap_or(0);
            // A hook uses the original handoff event to drive selection. Do
            // not create a second selector when recovering that same event.
            if let Some(run_id) = report_id.strip_prefix("hook_handoff_")
                && tx.execute(
                    "UPDATE wakeup_events SET available_at_ms = MAX(available_at_ms, ?2)
                     WHERE event_id = ?1 AND status IN ('pending', 'processing')",
                    params![format!("handoff:{run_id}"), avail],
                )? > 0
            {
                continue;
            }
            let deliv_ev_id = format!(
                "{}{report_id}",
                super::proactivity::PROACTIVITY_DELIVERY_EVENT_PREFIX
            );
            let prio = if urgent {
                super::wakeup::PRIORITY_URGENT_HOOK
            } else {
                PRIORITY_WORKER_HANDOFF
            };
            let changed = tx.execute(
                "INSERT INTO wakeup_events (
                    event_id, source_kind, priority, channel, chat_id, coalesce_key,
                    respect_quiet, payload_json, status, claim_token, claim_until_ms,
                    attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                ) VALUES (?1, 'worker_handoff', ?2, ?3, ?4, NULL, 0, ?5, 'pending', NULL, 0, 0, ?6, NULL, ?7, ?7)
                ON CONFLICT(event_id) DO UPDATE SET
                    status = 'pending',
                    claim_token = NULL,
                    claim_until_ms = 0,
                    available_at_ms = excluded.available_at_ms,
                    updated_at_ms = excluded.updated_at_ms
                WHERE wakeup_events.status != 'pending'
                   OR wakeup_events.available_at_ms < excluded.available_at_ms",
                params![
                    deliv_ev_id,
                    prio,
                    ch,
                    cid,
                    serde_json::json!({ "report_id": report_id }).to_string(),
                    avail,
                    now,
                ],
            )?;
            recovered += usize::from(changed > 0);
        }

        tx.commit()?;
        if recovered > 0 {
            self.wakeup_notify.notify_waiters();
        }
        Ok(recovered)
    }

    /// Claims a due `job_occurrences` row for worker execution, returning `None` if already reported,
    /// superseded, cancelled, or currently leased by another active worker.
    pub fn claim_job_occurrence_for_worker(
        &self,
        occurrence_id: &str,
        lease_ms: i64,
        now: i64,
    ) -> Result<Option<(ScheduledJobRecord, JobOccurrenceRecord, String)>> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;

        // If report already exists, just ensure `job_delivery` wakeup is queued and skip worker!
        let Some(mut occ) = tx
            .query_row(
                &format!("SELECT {OCC_COLS} FROM job_occurrences WHERE occurrence_id = ?1"),
                [occurrence_id],
                read_occurrence,
            )
            .optional()?
        else {
            return Ok(None);
        };
        let Some(job) = tx
            .query_row(
                &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
                [&occ.job_id],
                read_job,
            )
            .optional()?
        else {
            return Ok(None);
        };

        let report_exists: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM job_worker_reports WHERE occurrence_id = ?1)",
            [occurrence_id],
            |r| r.get(0),
        )?;
        if report_exists {
            let deliv_ev_id = format!("{JOB_DELIVERY_EVENT_PREFIX}{occurrence_id}");
            tx.execute(
                "INSERT INTO wakeup_events (
                    event_id, source_kind, priority, channel, chat_id, coalesce_key,
                    respect_quiet, payload_json, status, claim_token, claim_until_ms,
                    attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
                ) VALUES (?1, 'worker_handoff', ?2, ?3, ?4, NULL, 0, ?5, 'pending', NULL, 0, 0, ?6, NULL, ?7, ?7)
                ON CONFLICT(event_id) DO NOTHING",
                params![
                    deliv_ev_id,
                    PRIORITY_WORKER_HANDOFF,
                    job.target_channel,
                    job.target_chat_id,
                    serde_json::json!({ "occurrence_id": occurrence_id, "job_id": job.job_id })
                        .to_string(),
                    occ.deliver_not_before_ms,
                    now,
                ],
            )?;
            tx.commit()?;
            self.wakeup_notify.notify_waiters();
            return Ok(None);
        }

        if !job.enabled
            || job.status != "active"
            || job.version != occ.job_version
            || matches!(
                occ.status.as_str(),
                "superseded" | "cancelled" | "expired" | "handed_off" | "report_ready" | "failed"
            )
        {
            tx.execute(
                "UPDATE job_occurrences
                 SET status = CASE WHEN status IN ('queued', 'running') THEN 'cancelled' ELSE status END,
                     claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
                 WHERE occurrence_id = ?1",
                params![occurrence_id, now],
            )?;
            tx.commit()?;
            return Ok(None);
        }

        if occ.status == "running" && occ.claim_until_ms > now {
            return Ok(None);
        }

        let token = Uuid::now_v7().to_string();
        let until = now.saturating_add(lease_ms.max(5_000));
        tx.execute(
            "UPDATE job_occurrences
             SET status = 'running',
                 claim_token = ?2,
                 claim_until_ms = ?3,
                 attempts = attempts + 1,
                 updated_at_ms = ?4
             WHERE occurrence_id = ?1",
            params![occurrence_id, token, until, now],
        )?;
        occ.status = "running".into();
        occ.claim_token = Some(token.clone());
        occ.claim_until_ms = until;
        occ.attempts += 1;
        occ.updated_at_ms = now;
        tx.commit()?;
        Ok(Some((job, occ, token)))
    }

    pub fn fail_job_occurrence_attempt(
        &self,
        occurrence_id: &str,
        claim_token: &str,
        error: &str,
        max_retries: i64,
        now: i64,
    ) -> Result<()> {
        let cap = max_retries.max(1);
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let changed = tx.execute(
            "UPDATE job_occurrences
             SET status = CASE WHEN attempts >= ?4 THEN 'failed' ELSE 'queued' END,
                 claim_token = NULL,
                 claim_until_ms = 0,
                 last_error = ?3,
                 updated_at_ms = ?5
             WHERE occurrence_id = ?1 AND claim_token = ?2 AND status = 'running'",
            params![occurrence_id, claim_token, error, cap, now],
        )?;
        if changed > 0
            && let Some((job_id, status)) = tx
                .query_row(
                    "SELECT job_id, status FROM job_occurrences WHERE occurrence_id = ?1",
                    [occurrence_id],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
                )
                .optional()?
            && status == "failed"
        {
            tx.execute(
                "UPDATE scheduled_jobs
                 SET status = 'completed',
                     status_reason = 'worker failed after max retries',
                     updated_at_ms = ?2
                 WHERE job_id = ?1 AND schedule_kind = 'once' AND status = 'active'
                   AND version = (SELECT job_version FROM job_occurrences WHERE occurrence_id = ?3)",
                params![job_id, now, occurrence_id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Atomically validates the worker's `claim_token` and job active/version status, persists
    /// `job_worker_reports(delivery_status = 'pending_selection')`, transitions `job_occurrences`
    /// to `'report_ready'`, and enqueues `job_delivery:<occurrence_id>` into `wakeup_events`.
    pub fn submit_job_worker_report(
        &self,
        occurrence_id: &str,
        claim_token: &str,
        report_markdown: &str,
        now: i64,
    ) -> Result<bool> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(occ) = tx
            .query_row(
                &format!("SELECT {OCC_COLS} FROM job_occurrences WHERE occurrence_id = ?1"),
                [occurrence_id],
                read_occurrence,
            )
            .optional()?
        else {
            return Ok(false);
        };
        if occ.status == "cancelled" {
            return Ok(false);
        }
        if occ.status != "running" || occ.claim_token.as_deref() != Some(claim_token) {
            bail!("occurrence `{occurrence_id}` lease token lost or superseded before report commit");
        }
        let Some(job) = tx
            .query_row(
                &format!("SELECT {JOB_COLS} FROM scheduled_jobs WHERE job_id = ?1"),
                [&occ.job_id],
                read_job,
            )
            .optional()?
        else {
            return Ok(false);
        };
        if !job.enabled || job.status != "active" || job.version != occ.job_version {
            tx.execute(
                "UPDATE job_occurrences
                 SET status = 'cancelled', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
                 WHERE occurrence_id = ?1",
                params![occurrence_id, now],
            )?;
            tx.commit()?;
            return Ok(false);
        }
        if let Some(item_id) = job.tracked_item_id.as_deref().filter(|s| !s.is_empty()) {
            let item_active: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM tracked_items WHERE item_id = ?1 AND status = 'active')",
                [item_id],
                |r| r.get(0),
            )?;
            if !item_active {
                tx.execute(
                    "UPDATE job_occurrences
                     SET status = 'cancelled', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
                     WHERE occurrence_id = ?1",
                    params![occurrence_id, now],
                )?;
                tx.commit()?;
                return Ok(false);
            }
        }

        tx.execute(
            "INSERT INTO job_worker_reports (
                occurrence_id, job_id, job_version, report_markdown, delivery_status,
                decision, decision_reason, defer_until_ms, defer_condition, delivery_id,
                created_at_ms, decided_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, 'pending_selection', NULL, '', NULL, NULL, NULL, ?5, NULL, ?5)
            ON CONFLICT(occurrence_id) DO NOTHING",
            params![
                occurrence_id,
                occ.job_id,
                occ.job_version,
                report_markdown,
                now,
            ],
        )?;
        tx.execute(
            "UPDATE job_occurrences
             SET status = 'report_ready', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
             WHERE occurrence_id = ?1",
            params![occurrence_id, now],
        )?;

        let deliv_ev_id = format!("{JOB_DELIVERY_EVENT_PREFIX}{occurrence_id}");
        tx.execute(
            "INSERT INTO wakeup_events (
                event_id, source_kind, priority, channel, chat_id, coalesce_key,
                respect_quiet, payload_json, status, claim_token, claim_until_ms,
                attempts, available_at_ms, last_error, created_at_ms, updated_at_ms
            ) VALUES (?1, 'worker_handoff', ?2, ?3, ?4, NULL, 0, ?5, 'pending', NULL, 0, 0, ?6, NULL, ?7, ?7)
            ON CONFLICT(event_id) DO UPDATE SET
                status = CASE WHEN wakeup_events.status IN ('done', 'failed') THEN 'pending' ELSE wakeup_events.status END,
                available_at_ms = excluded.available_at_ms,
                updated_at_ms = excluded.updated_at_ms",
            params![
                deliv_ev_id,
                PRIORITY_WORKER_HANDOFF,
                job.target_channel,
                job.target_chat_id,
                serde_json::json!({
                    "occurrence_id": occurrence_id,
                    "job_id": job.job_id,
                })
                .to_string(),
                occ.deliver_not_before_ms,
                now,
            ],
        )?;

        tx.commit()?;
        self.wakeup_notify.notify_waiters();
        Ok(true)
    }

    /// Records the result of a `tracked_item_id`-linked scheduled occurrence whose research &
    /// notification decision was executed by `crate::tracking::run_tracking_research_with_worker_target`.
    #[allow(clippy::too_many_arguments)]
    pub fn record_tracking_job_occurrence_outcome(
        &self,
        occurrence_id: &str,
        claim_token: &str,
        summary: &str,
        decision: &str,
        reason: &str,
        delivery_id: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(occ) = tx
            .query_row(
                &format!("SELECT {OCC_COLS} FROM job_occurrences WHERE occurrence_id = ?1"),
                [occurrence_id],
                read_occurrence,
            )
            .optional()?
        else {
            return Ok(());
        };
        if occ.claim_token.as_deref() != Some(claim_token) {
            return Ok(());
        }
        let is_notify = decision == "notify" && delivery_id.is_some();
        let deliv_status = if is_notify { "notified" } else { "skipped" };
        let norm_decision = if is_notify { "notify" } else { "skip" };
        tx.execute(
            "INSERT INTO job_worker_reports (
                occurrence_id, job_id, job_version, report_markdown, delivery_status,
                decision, decision_reason, defer_until_ms, defer_condition, delivery_id,
                created_at_ms, decided_at_ms, updated_at_ms
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, NULL, ?8, ?9, ?9, ?9)
            ON CONFLICT(occurrence_id) DO UPDATE SET
                delivery_status = excluded.delivery_status,
                decision = excluded.decision,
                decision_reason = excluded.decision_reason,
                delivery_id = excluded.delivery_id,
                decided_at_ms = excluded.decided_at_ms,
                updated_at_ms = excluded.updated_at_ms",
            params![
                occurrence_id,
                occ.job_id,
                occ.job_version,
                summary,
                deliv_status,
                norm_decision,
                reason,
                delivery_id,
                now,
            ],
        )?;
        tx.execute(
            "UPDATE job_occurrences
             SET status = 'handed_off', claim_token = NULL, claim_until_ms = 0, updated_at_ms = ?2
             WHERE occurrence_id = ?1",
            params![occurrence_id, now],
        )?;
        tx.execute(
            "UPDATE scheduled_jobs
             SET status = 'completed', updated_at_ms = ?2
             WHERE job_id = ?1 AND schedule_kind = 'once' AND status = 'active'",
            params![occ.job_id, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Atomically commits MainAgent's `notify` decision, stable `outbox_sched:<occurrence_id>`
    /// outbox delivery record, `background_summary` conversation history entry, and `outbox_delivery` wakeup.
    #[allow(clippy::too_many_arguments)]
    pub fn commit_scheduled_report_notify(
        &self,
        occurrence_id: &str,
        reason: &str,
        channel: Option<String>,
        chat_id: Option<String>,
        active_session_key: Option<&str>,
        messages: Vec<String>,
        tracked_item_id: Option<String>,
        now: i64,
    ) -> Result<Option<String>> {
        if messages.is_empty() {
            self.commit_scheduled_report_skip(occurrence_id, reason, false, now)?;
            return Ok(None);
        }
        let delivery_id = format!("{OUTBOX_SCHED_PREFIX}{occurrence_id}");
        let joined_summary = messages.join("\n\n");
        let (single_text, multi_messages) = if messages.len() == 1 {
            (messages[0].clone(), Vec::new())
        } else {
            (String::new(), messages)
        };
        let tracked_item_for_run = tracked_item_id.clone();
        let reply = StoredChatReply {
            channel,
            chat_id,
            text: single_text,
            messages: multi_messages,
            tracked_item_id,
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

        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let Some(report) = tx
            .query_row(
                &format!("SELECT {REPORT_COLS} FROM job_worker_reports WHERE occurrence_id = ?1"),
                [occurrence_id],
                read_report,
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

        let current: bool = tx.query_row(
            "SELECT EXISTS (
                SELECT 1 FROM scheduled_jobs j
                WHERE j.job_id = ?1 AND j.version = ?2 AND j.enabled = 1 AND j.status = 'active'
                  AND j.tracked_item_id IS ?3
                  AND NOT EXISTS (SELECT 1 FROM runtime_kv
                                  WHERE key = 'cal_tracking_paused:' || j.tracked_item_id AND value_json = '1')
             )",
            params![report.job_id, report.job_version, tracked_item_for_run],
            |r| r.get(0),
        )?;
        if !current {
            Self::commit_scheduled_report_skip_in(
                &tx,
                occurrence_id,
                "job or linked tracking item changed during selection",
                true,
                now,
            )?;
            tx.commit()?;
            return Ok(None);
        }
        insert_delivery(&tx, &outbox, true)?;

        if let Some(sess_key) = active_session_key.filter(|s| !s.is_empty()) {
            let msg_id = format!("sched_msg_{occurrence_id}");
            tx.execute(
                "INSERT OR IGNORE INTO chat_messages (
                    id, session_key, role, content_json, reasoning, tool_calls_json, created_at_ms
                ) VALUES (?1, ?2, 'background_summary', ?3, NULL, NULL, ?4)",
                params![
                    msg_id,
                    sess_key,
                    serde_json::json!({ "text": joined_summary }).to_string(),
                    now,
                ],
            )?;
        }

        tx.execute(
            "UPDATE job_worker_reports
             SET delivery_status = 'notified',
                 decision = 'notify',
                 decision_reason = ?2,
                 defer_until_ms = NULL,
                 defer_condition = NULL,
                 delivery_id = ?3,
                 decided_at_ms = ?4,
                 updated_at_ms = ?4
             WHERE occurrence_id = ?1",
            params![occurrence_id, reason, delivery_id, now],
        )?;
        tx.execute(
            "UPDATE job_occurrences
             SET status = 'handed_off', updated_at_ms = ?2
             WHERE occurrence_id = ?1",
            params![occurrence_id, now],
        )?;
        tx.execute(
            "UPDATE scheduled_jobs
             SET status = 'completed', updated_at_ms = ?2
             WHERE job_id = ?1 AND schedule_kind = 'once' AND status = 'active'",
            params![report.job_id, now],
        )?;

        if let Some(item_id) = tracked_item_for_run {
            let run_id = format!("sched_track_{occurrence_id}");
            let appended = scheduled_update_count(&tx, occurrence_id, &run_id)?;
            Self::mark_research_updates_notified(&tx, &run_id, &item_id)?;
            let trig = format!("cron:{}", report.job_id);
            tx.execute(
                "INSERT OR IGNORE INTO tracking_research_runs (
                    run_id, item_id, trigger_kind, appended_updates, decision,
                    reason, summary, delivery_id, delivered, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, 'notify', ?5, ?6, ?7, 0, ?8)",
                params![
                    run_id,
                    item_id,
                    trig,
                    appended,
                    reason,
                    joined_summary,
                    delivery_id,
                    now,
                ],
            )?;
        }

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

        tx.commit()?;
        self.wakeup_notify.notify_waiters();
        Ok(Some(delivery_id))
    }

    pub fn commit_scheduled_report_defer(
        &self,
        occurrence_id: &str,
        reason: &str,
        defer_until_ms: i64,
        defer_condition: Option<&str>,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        tx.execute(
            "UPDATE job_worker_reports
             SET delivery_status = 'deferred',
                 decision = 'defer',
                 decision_reason = ?2,
                 defer_until_ms = ?3,
                 defer_condition = ?4,
                 decided_at_ms = ?5,
                 updated_at_ms = ?5
             WHERE occurrence_id = ?1 AND delivery_status IN ('pending_selection', 'deferred')",
            params![occurrence_id, reason, defer_until_ms, defer_condition, now],
        )?;
        tx.commit()?;
        Ok(())
    }

    pub fn commit_scheduled_report_skip(
        &self,
        occurrence_id: &str,
        reason: &str,
        aborted: bool,
        now: i64,
    ) -> Result<()> {
        let mut conn = self.lock();
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        Self::commit_scheduled_report_skip_in(&tx, occurrence_id, reason, aborted, now)?;
        tx.commit()?;
        Ok(())
    }

    pub(super) fn commit_scheduled_report_skip_in(
        tx: &rusqlite::Transaction<'_>,
        occurrence_id: &str,
        reason: &str,
        aborted: bool,
        now: i64,
    ) -> Result<()> {
        let Some(report) = tx
            .query_row(
                &format!("SELECT {REPORT_COLS} FROM job_worker_reports WHERE occurrence_id = ?1"),
                [occurrence_id],
                read_report,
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
        let deliv_status = if aborted { "aborted" } else { "skipped" };
        let occ_status = if aborted { "cancelled" } else { "handed_off" };
        tx.execute(
            "UPDATE job_worker_reports
             SET delivery_status = ?2,
                 decision = 'skip',
                 decision_reason = ?3,
                 defer_until_ms = NULL,
                 defer_condition = NULL,
                 decided_at_ms = ?4,
                 updated_at_ms = ?4
             WHERE occurrence_id = ?1",
            params![occurrence_id, deliv_status, reason, now],
        )?;
        tx.execute(
            "UPDATE job_occurrences
             SET status = ?2, updated_at_ms = ?3
             WHERE occurrence_id = ?1",
            params![occurrence_id, occ_status, now],
        )?;
        if !aborted {
            tx.execute(
                "UPDATE scheduled_jobs
                 SET status = 'completed', updated_at_ms = ?2
                 WHERE job_id = ?1 AND schedule_kind = 'once' AND status = 'active'",
                params![report.job_id, now],
            )?;
        }
        let linked_item: Option<String> = tx
            .query_row(
                "SELECT tracked_item_id FROM scheduled_jobs WHERE job_id = ?1",
                [&report.job_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        if let Some(item_id) = linked_item {
            let run_id = format!("sched_track_{occurrence_id}");
            let appended = scheduled_update_count(tx, occurrence_id, &run_id)?;
            let trig = format!("cron:{}", report.job_id);
            let run_decision = if aborted { "inactive_abort" } else { "skip" };
            tx.execute(
                "INSERT OR IGNORE INTO tracking_research_runs (
                    run_id, item_id, trigger_kind, appended_updates, decision,
                    reason, summary, delivery_id, delivered, created_at_ms
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, NULL, 0, ?8)",
                params![
                    run_id,
                    item_id,
                    trig,
                    appended,
                    run_decision,
                    reason,
                    report.report_markdown,
                    now,
                ],
            )?;
        }
        Ok(())
    }
}
