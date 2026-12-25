use std::collections::HashSet;
use std::time::Duration;

use anyhow::{Context, Result, anyhow, ensure};
use croner::Cron;
use croner::parser::{CronParser, Seconds, Year};
use jiff::{Timestamp, tz::TimeZone};
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;
use tracing::warn;

use crate::config::{CronTaskConfig, SchedulerConfig};
use crate::store::{NewWakeupEvent, PRIORITY_TIMER_TASK, Store, now_ms};

const MINUTE_MS: i64 = 60_000;
pub(crate) const EVENT_PREFIX: &str = "cron:";

pub(crate) struct CronTask<'a> {
    config: &'a CronTaskConfig,
    cron: Cron,
    timezone: TimeZone,
}

pub(crate) fn parse_five_field_cron(expr: &str, label: &str) -> Result<Cron> {
    ensure!(
        expr.split_whitespace().count() == 5,
        "cron task `{label}` requires a five-field cron expression"
    );
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .year(Year::Disallowed)
        .build()
        .parse(expr)
        .map_err(|_| anyhow!("cron task `{label}` has an invalid cron expression"))
}

pub(crate) fn cron_matches_at(cron: &Cron, timezone: &TimeZone, scheduled_at: Timestamp) -> Result<bool> {
    let local = scheduled_at.to_zoned(timezone.clone());
    Ok(cron.is_time_matching(&wall_minute(&local)?)?)
}

fn wall_minute(local: &jiff::Zoned) -> Result<chrono::NaiveDateTime> {
    chrono::NaiveDate::from_ymd_opt(
        local.year().into(),
        local.month() as u32,
        local.day() as u32,
    )
    .and_then(|date| date.and_hms_opt(local.hour() as u32, local.minute() as u32, 0))
    .context("invalid local cron time")
}

/// Validates a 5-field cron expression + IANA timezone and computes the next matching UTC epoch ms,
/// advancing calendar fields directly (so sparse schedules like leap-day Feb 29 >1 year away resolve
/// immediately) while preserving the scheduler's exact DST gap/fold semantics.
pub fn validate_and_next_occurrence_ms(
    cron_expr: &str,
    tz_name: &str,
    after_ms: i64,
) -> Result<Option<i64>> {
    let cron = parse_five_field_cron(cron_expr.trim(), "cron")?;
    let tz = TimeZone::get(tz_name.trim())
        .map_err(|_| anyhow!("invalid IANA time zone `{}`", tz_name.trim()))?;
    let mut cursor_ms = (after_ms.div_euclid(MINUTE_MS) + 1)
        .checked_mul(MINUTE_MS)
        .context("next cron minute out of range")?;

    // Within each constant-offset interval wall time and UTC advance together. If the
    // next local match would cross an offset change, restart at the transition instead:
    // a gap skips invalid wall minutes and a fold revisits them in real-time order.
    // Keep the search bounded even for an expression that always lands in a gap.
    for _ in 0..512 {
        let cursor = Timestamp::from_millisecond(cursor_ms)?;
        let local = cursor.to_zoned(tz.clone());
        let Ok(matched) = cron.find_next_occurrence(&wall_minute(&local)?, true) else {
            return Ok(None);
        };
        use chrono::{Datelike, Timelike};
        let civil = jiff::civil::DateTime::new(
            matched.year().try_into()?,
            matched.month() as i8,
            matched.day() as i8,
            matched.hour() as i8,
            matched.minute() as i8,
            0,
            0,
        )?;
        let candidate = utc_minute_at_or_after(local.offset().to_timestamp(civil)?);
        if let Some(change) = tz.following(cursor).next()
            && change.timestamp().as_millisecond() <= candidate
        {
            cursor_ms = utc_minute_at_or_after(change.timestamp());
            continue;
        }
        // Historical sub-minute LMT offsets can shift `utc_minute_at_or_after` into the next
        // local wall minute; verify `candidate` actually matches `cron` before returning.
        let candidate_ts = Timestamp::from_millisecond(candidate)?;
        if !cron_matches_at(&cron, &tz, candidate_ts)? {
            cursor_ms = candidate
                .checked_add(MINUTE_MS)
                .context("next cron minute out of range")?;
            continue;
        }
        return Ok(Some(candidate));
    }
    Ok(None)
}

// Historical zone offsets and transitions may have sub-minute precision. The
// scheduler only ticks on UTC minute boundaries; Jiff timestamps fit safely in i64 ms.
fn utc_minute_at_or_after(ts: Timestamp) -> i64 {
    let ms = ts.as_millisecond();
    ms + (-ms).rem_euclid(MINUTE_MS)
}

impl<'a> CronTask<'a> {
    fn compile(config: &'a CronTaskConfig) -> Result<Self> {
        let id = &config.id;
        ensure!(
            !id.is_empty()
                && id.len() <= 64
                && id
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_-".contains(&b)),
            "cron task id must contain 1–64 ASCII letters, digits, hyphens or underscores"
        );
        ensure!(
            !config.prompt.trim().is_empty(),
            "cron task `{id}` has an empty prompt"
        );
        let cron = parse_five_field_cron(&config.cron, id)?;
        let timezone = TimeZone::get(&config.timezone)
            .map_err(|_| anyhow!("cron task `{id}` requires an IANA time zone"))?;
        Ok(Self {
            config,
            cron,
            timezone,
        })
    }

    fn matches(&self, scheduled_at: Timestamp) -> Result<bool> {
        cron_matches_at(&self.cron, &self.timezone, scheduled_at)
    }
}

pub(crate) fn compile_tasks(configs: &[CronTaskConfig]) -> Result<Vec<CronTask<'_>>> {
    let mut ids = HashSet::new();
    configs
        .iter()
        .map(|config| {
            let task = CronTask::compile(config)?;
            ensure!(
                ids.insert(&config.id),
                "duplicate cron task id `{}`",
                config.id
            );
            Ok(task)
        })
        .collect()
}

#[derive(Debug, Serialize, Deserialize)]
pub(crate) struct CronOccurrence {
    task_id: String,
    pub(crate) scheduled_at_ms: i64,
}

impl CronOccurrence {
    pub(crate) fn event_id(&self) -> String {
        format!("{EVENT_PREFIX}{}:{}", self.task_id, self.scheduled_at_ms)
    }

    pub(crate) fn configured_task<'a>(
        &self,
        config: &'a SchedulerConfig,
    ) -> Result<Option<&'a CronTaskConfig>> {
        if !config.enabled {
            return Ok(None);
        }
        let Some(task) = config
            .cron_tasks
            .iter()
            .find(|task| task.id == self.task_id)
        else {
            return Ok(None);
        };
        ensure!(
            self.scheduled_at_ms.rem_euclid(MINUTE_MS) == 0,
            "invalid cron minute"
        );
        let scheduled_at = Timestamp::from_millisecond(self.scheduled_at_ms)?;
        Ok(CronTask::compile(task)?
            .matches(scheduled_at)?
            .then_some(task))
    }

    pub(crate) fn dynamic_task(
        &self,
        config: &SchedulerConfig,
        store: &Store,
    ) -> Result<Option<crate::store::ScheduledCronTaskRecord>> {
        if !config.enabled {
            return Ok(None);
        }
        let Some(task) = store.get_scheduled_cron_task(&self.task_id)? else {
            return Ok(None);
        };
        if task.status != "active" || self.scheduled_at_ms <= task.created_at_ms {
            return Ok(None);
        }
        if let Some(item_id) = task.tracked_item_id.as_deref()
            && !store.is_tracked_item_active(item_id)?
        {
            return Ok(None);
        }
        ensure!(
            self.scheduled_at_ms.rem_euclid(MINUTE_MS) == 0,
            "invalid cron minute"
        );
        let scheduled_at = Timestamp::from_millisecond(self.scheduled_at_ms)?;
        let cron = parse_five_field_cron(&task.cron_expr, &task.task_id)?;
        let tz = TimeZone::get(&task.timezone)
            .map_err(|_| anyhow!("cron task `{}` has invalid IANA time zone", task.task_id))?;
        Ok(cron_matches_at(&cron, &tz, scheduled_at)?.then_some(task))
    }
}

/// Maximum in-process missed-tick catch-up window (`15` minutes) while `cron::run` is active,
/// preventing short laptop sleep / SQLite lock / CPU stalls >60s from dropping a cron firing
/// while preserving cold-restart non-backfill behavior.
const MAX_MISSED_TICK_CATCHUP_MINUTES: i64 = 15;

pub(crate) fn enqueue_due_all(
    configs: &[CronTaskConfig],
    default_timezone: &str,
    store: &Store,
    now: i64,
) -> Result<usize> {
    let tasks = compile_tasks(configs)?;
    enqueue_due_with_tz(&tasks, default_timezone, store, now)
}

pub(super) async fn run(
    cfg: &crate::config::AgentConfig,
    store: &Store,
    shutdown: CancellationToken,
) -> Result<()> {
    let tasks = compile_tasks(&cfg.scheduler.cron_tasks)?;
    crate::tools::schedule::refresh_existing_schedule_projections(store, cfg);
    let mut last_checked_minute_ms: Option<i64> = None;
    let mut ticker = tokio::time::interval(Duration::from_secs(10));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            _ = ticker.tick() => {}
        }
        let now = now_ms();
        let current_minute_ms = now.div_euclid(MINUTE_MS) * MINUTE_MS;
        let from_minute_ms = match last_checked_minute_ms {
            Some(prev) if current_minute_ms > prev => (prev + MINUTE_MS)
                .max(current_minute_ms - MAX_MISSED_TICK_CATCHUP_MINUTES * MINUTE_MS),
            _ => current_minute_ms,
        };
        match enqueue_due_range_with_tz(&tasks, &cfg.timezone, store, from_minute_ms, now) {
            Ok(_) => {
                last_checked_minute_ms = Some(current_minute_ms);
                crate::tools::schedule::refresh_existing_schedule_projections(store, cfg);
            }
            Err(err) => warn!(%err, "could not enqueue due cron tasks"),
        }
    }
}

#[cfg(test)]
fn enqueue_due(tasks: &[CronTask<'_>], store: &Store, now: i64) -> Result<usize> {
    enqueue_due_with_tz(tasks, "UTC", store, now)
}

fn enqueue_due_with_tz(
    tasks: &[CronTask<'_>],
    default_timezone: &str,
    store: &Store,
    now: i64,
) -> Result<usize> {
    let scheduled_at_ms = now.div_euclid(MINUTE_MS) * MINUTE_MS;
    enqueue_due_range_with_tz(tasks, default_timezone, store, scheduled_at_ms, now)
}

fn enqueue_due_range_with_tz(
    tasks: &[CronTask<'_>],
    default_timezone: &str,
    store: &Store,
    from_minute_ms: i64,
    now: i64,
) -> Result<usize> {
    let end_minute_ms = now.div_euclid(MINUTE_MS) * MINUTE_MS;
    let start_minute_ms = from_minute_ms
        .div_euclid(MINUTE_MS)
        .saturating_mul(MINUTE_MS)
        .min(end_minute_ms);
    let mut enqueued = 0;
    let mut static_ids = HashSet::with_capacity(tasks.len());
    for task in tasks {
        static_ids.insert(task.config.id.as_str());
    }

    let mut minute_ms = start_minute_ms;
    while minute_ms <= end_minute_ms {
        let scheduled_at = Timestamp::from_millisecond(minute_ms)?;
        for task in tasks {
            if task.matches(scheduled_at)? {
                let occurrence = CronOccurrence {
                    task_id: task.config.id.clone(),
                    scheduled_at_ms: minute_ms,
                };
                enqueued += usize::from(store.enqueue_wakeup_event(&NewWakeupEvent {
                    event_id: occurrence.event_id(),
                    source_kind: "timer_task".into(),
                    priority: PRIORITY_TIMER_TASK,
                    channel: None,
                    chat_id: None,
                    coalesce_key: None,
                    respect_quiet: false,
                    payload_json: serde_json::to_string(&occurrence)?,
                    debounce_ms: 0,
                    max_coalesce_ms: 0,
                    available_at_ms: Some(minute_ms),
                })?);
            }
        }
        let Some(next) = minute_ms.checked_add(MINUTE_MS) else {
            break;
        };
        minute_ms = next;
    }
    enqueued += store.enqueue_due_scheduled_jobs(default_timezone, &static_ids, now)?;
    Ok(enqueued)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AgentConfig;

    fn task(id: &str, cron: &str, timezone: &str) -> CronTaskConfig {
        CronTaskConfig {
            id: id.into(),
            cron: cron.into(),
            timezone: timezone.into(),
            prompt: "核查今天的日程".into(),
        }
    }

    fn ms(utc: &str) -> i64 {
        utc.parse::<Timestamp>().unwrap().as_millisecond()
    }

    #[test]
    fn loads_explicit_cron_tasks_and_rejects_invalid_settings() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let config_path = dir.path().join("agent.toml");
        let defaults = AgentConfig::load(Some(&config_path))?;
        assert!(defaults.scheduler.cron_tasks.is_empty());

        let config = r#"
[[scheduler.cron_tasks]]
id = "weekly-review"
cron = "*/15 9-10 1 JAN,MAR MON"
timezone = "Asia/Shanghai"
prompt = "核查今天的日程"
"#;
        let defaults = toml::to_string(&AgentConfig::default())?;
        std::fs::write(&config_path, format!("{defaults}\n{config}"))?;
        let cfg = AgentConfig::load(Some(&config_path))?;
        assert_eq!(cfg.scheduler.cron_tasks[0].id, "weekly-review");

        for invalid in [
            config.replace("*/15 9-10 1 JAN,MAR MON", "@daily"),
            config.replace("*/15 9-10 1 JAN,MAR MON", "0 0 9 * * *"),
            config.replace("*/15 9-10 1 JAN,MAR MON", "60 9 * * *"),
            config.replace("*/15 9-10 1 JAN,MAR MON", "MON 9 * * *"),
            config.replace("Asia/Shanghai", "+08:00"),
            config.replace("Asia/Shanghai", "Invalid/Zone"),
            config.replace("timezone = \"Asia/Shanghai\"", ""),
            config.replace("weekly-review", "weekly:review"),
            config.replace("核查今天的日程", " "),
            format!("{config}{config}"),
            format!("{config}command = 'echo disallowed'\n"),
        ] {
            std::fs::write(&config_path, invalid)?;
            assert!(AgentConfig::load(Some(&config_path)).is_err());
        }
        Ok(())
    }

    #[test]
    fn matches_cron_fields_against_the_task_timezone() -> Result<()> {
        let config = task("review", "*/15 9-10 1 JAN,MAR MON", "Asia/Shanghai");
        let compiled = CronTask::compile(&config)?;
        for (instant, expected) in [
            ("2026-01-01T02:15:00Z", true), // Day of month
            ("2026-01-05T01:30:00Z", true), // Monday
            ("2026-01-05T01:16:00Z", false),
            ("2026-01-05T03:00:00Z", false),
            ("2026-01-06T01:30:00Z", false),
            ("2026-02-01T01:30:00Z", false),
        ] {
            assert_eq!(compiled.matches(instant.parse()?)?, expected, "{instant}");
        }
        Ok(())
    }

    #[test]
    fn skips_elapsed_minutes_and_deduplicates_wakeups_across_restarts() -> Result<()> {
        let dir = tempfile::tempdir()?;
        let db = dir.path().join("agent.db");
        let configs = [
            task("review", "15 9 * * *", "Asia/Shanghai"),
            task("second", "15 9 * * *", "Asia/Shanghai"),
        ];
        let tasks = compile_tasks(&configs)?;
        let scheduled_at_ms = ms("2026-12-09T01:15:00Z");
        let event_id = format!("cron:review:{scheduled_at_ms}");
        {
            let store = Store::open(&db)?;
            let missed = scheduled_at_ms - 24 * 60 * MINUTE_MS;
            assert_eq!(enqueue_due(&tasks, &store, missed + MINUTE_MS)?, 0);
            assert_eq!(enqueue_due(&tasks, &store, scheduled_at_ms - 1)?, 0);
            assert_eq!(enqueue_due(&tasks, &store, scheduled_at_ms + 1_000)?, 2);
            assert_eq!(enqueue_due(&tasks, &store, scheduled_at_ms + 59_999)?, 0);
            let records = store.list_wakeup_events(None, 10)?;
            assert_eq!(records.len(), 2);
            assert!(records.iter().all(|r| r.available_at_ms == scheduled_at_ms));
            assert!(
                store
                    .claim_next_wakeup_event(scheduled_at_ms, false, 90_000)?
                    .is_some()
            );
        }
        let store = Store::open(&db)?;
        let restarted_at = scheduled_at_ms + 30_000;
        assert_eq!(store.mark_stale_processing_on_startup(restarted_at)?, 1);
        assert_eq!(enqueue_due(&tasks, &store, restarted_at)?, 0);
        for _ in 0..2 {
            let recovered = store
                .claim_next_wakeup_event(restarted_at, false, 90_000)?
                .unwrap();
            assert!(store.complete_wakeup_event(
                &recovered.event_id,
                recovered.claim_token.as_deref().unwrap()
            )?);
        }
        assert_eq!(store.get_wakeup_event(&event_id)?.unwrap().status, "done");
        assert_eq!(enqueue_due(&tasks, &store, scheduled_at_ms + 59_999)?, 0);
        assert_eq!(enqueue_due(&tasks, &store, scheduled_at_ms + MINUTE_MS)?, 0);
        assert_eq!(
            enqueue_due(&tasks, &store, scheduled_at_ms + 24 * 60 * MINUTE_MS)?,
            2
        );
        Ok(())
    }

    #[test]
    fn next_occurrence_crosses_multiple_transitions_for_sparse_schedules() -> Result<()> {
        assert_eq!(
            validate_and_next_occurrence_ms(
                "30 9 29 2 *",
                "America/New_York",
                ms("2025-01-01T00:00:00Z"),
            )?,
            Some(ms("2028-02-29T14:30:00Z"))
        );
        assert!(validate_and_next_occurrence_ms("* * * * *", "UTC", i64::MAX).is_err());
        Ok(())
    }

    #[test]
    fn next_occurrence_visits_both_sides_of_a_fold_in_utc_order() -> Result<()> {
        let mut after = ms("2026-11-01T04:59:59Z");
        for expected in [
            "2026-11-01T05:00:00Z", // 01:00 EDT
            "2026-11-01T05:30:00Z", // 01:30 EDT, not the second 01:00 yet
            "2026-11-01T06:00:00Z", // 01:00 EST
            "2026-11-01T06:30:00Z", // 01:30 EST
            "2026-11-01T07:00:00Z",
        ] {
            let next = validate_and_next_occurrence_ms("*/30 * * * *", "America/New_York", after)?;
            assert_eq!(next, Some(ms(expected)));
            after = next.unwrap();
        }
        Ok(())
    }

    #[test]
    fn next_occurrence_keeps_first_real_minute_after_half_hour_gap() -> Result<()> {
        // Lord Howe jumps from 01:59 to 02:30. Resolving 02:15 to 02:45 would
        // incorrectly skip today's actual 02:30 occurrence.
        assert_eq!(
            validate_and_next_occurrence_ms(
                "15,30 2 * * *",
                "Australia/Lord_Howe",
                ms("2026-10-03T15:00:00Z"),
            )?,
            Some(ms("2026-10-03T15:30:00Z"))
        );
        Ok(())
    }

    #[test]
    fn dst_gaps_are_skipped_and_fold_instants_are_distinct() -> Result<()> {
        let store = Store::open_in_memory()?;
        let configs = [
            task("spring", "30 2 * * *", "America/New_York"),
            task("fall", "30 1 * * *", "America/New_York"),
        ];
        let tasks = compile_tasks(&configs)?;
        assert_eq!(enqueue_due(&tasks, &store, ms("2026-03-07T07:30:00Z"))?, 1);
        for instant in [
            "2026-03-08T06:59:00Z",
            "2026-03-08T07:00:00Z",
            "2026-03-08T07:30:00Z",
        ] {
            assert_eq!(enqueue_due(&tasks, &store, ms(instant))?, 0);
        }
        for instant in ["2026-11-01T05:30:00Z", "2026-11-01T06:30:00Z"] {
            let scheduled_at_ms = ms(instant);
            assert_eq!(enqueue_due(&tasks, &store, scheduled_at_ms)?, 1);
            assert_eq!(enqueue_due(&tasks, &store, scheduled_at_ms + 2_000)?, 0);
            assert!(
                store
                    .get_wakeup_event(&format!("cron:fall:{scheduled_at_ms}"))?
                    .is_some()
            );
        }
        Ok(())
    }

    #[test]
    fn catches_up_in_process_missed_cron_minutes_across_runtime_stall() -> Result<()> {
        let store = Store::open_in_memory()?;
        let configs = [task("heartbeat", "15,17 9 * * *", "Asia/Shanghai")];
        let tasks = compile_tasks(&configs)?;
        // Simulate last checked minute at 01:14Z (`09:14 CST`), followed by a 3-minute stall
        // waking up at 01:17:20Z (`09:17:20 CST`): both 09:15 and 09:17 must be enqueued once!
        let from_minute = ms("2026-12-09T01:15:00Z");
        let stalled_now = ms("2026-12-09T01:17:20Z");
        assert_eq!(
            enqueue_due_range_with_tz(&tasks, "Asia/Shanghai", &store, from_minute, stalled_now)?,
            2
        );
        assert!(
            store
                .get_wakeup_event(&format!("cron:heartbeat:{}", ms("2026-12-09T01:15:00Z")))?
                .is_some()
        );
        assert!(
            store
                .get_wakeup_event(&format!("cron:heartbeat:{}", ms("2026-12-09T01:17:00Z")))?
                .is_some()
        );
        Ok(())
    }
}
