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
    let wall_time = chrono::NaiveDate::from_ymd_opt(
        local.year().into(),
        local.month() as u32,
        local.day() as u32,
    )
    .and_then(|date| date.and_hms_opt(local.hour() as u32, local.minute() as u32, 0))
    .context("invalid local cron time")?;
    Ok(cron.is_time_matching(&wall_time)?)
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
    let min_utc_ms = (after_ms.div_euclid(MINUTE_MS) + 1) * MINUTE_MS;
    let min_ts = Timestamp::from_millisecond(min_utc_ms)?;
    let min_local = min_ts.to_zoned(tz.clone());
    let prev_local = Timestamp::from_millisecond(min_utc_ms.saturating_sub(3 * 3_600_000))?
        .to_zoned(tz.clone());
    let next_local = Timestamp::from_millisecond(min_utc_ms.saturating_add(3 * 3_600_000))?
        .to_zoned(tz.clone());
    let near_dst_transition =
        min_local.offset() != prev_local.offset() || min_local.offset() != next_local.offset();
    let start_local = if near_dst_transition {
        prev_local
    } else {
        min_local
    };
    let mut cursor = chrono::NaiveDate::from_ymd_opt(
        start_local.year().into(),
        start_local.month() as u32,
        start_local.day() as u32,
    )
    .and_then(|d| d.and_hms_opt(start_local.hour() as u32, start_local.minute() as u32, 0))
    .context("invalid local start time")?;
    let mut inclusive = true;

    for _ in 0..512 {
        let Ok(matched) = cron.find_next_occurrence(&cursor, inclusive) else {
            return Ok(None);
        };
        use chrono::{Datelike, Timelike};
        let civil_dt = jiff::civil::date(
            matched.year() as i16,
            matched.month() as i8,
            matched.day() as i8,
        )
        .at(matched.hour() as i8, matched.minute() as i8, 0, 0);
        let amb = tz.to_ambiguous_zoned(civil_dt);
        let earlier_zoned = amb.clone().earlier()?;
        let later_zoned = amb.later()?;
        if later_zoned.datetime() != civil_dt {
            let after_gap = later_zoned.datetime();
            if let Some(jumped) = chrono::NaiveDate::from_ymd_opt(
                after_gap.year().into(),
                after_gap.month() as u32,
                after_gap.day() as u32,
            )
            .and_then(|d| {
                d.and_hms_opt(
                    after_gap.hour() as u32,
                    after_gap.minute() as u32,
                    0,
                )
            })
                && jumped > matched
            {
                cursor = jumped;
                inclusive = true;
                continue;
            }
        }
        let mut candidates = [earlier_zoned.timestamp(), later_zoned.timestamp()];
        candidates.sort();
        for ts in candidates {
            let ms = ts.as_millisecond();
            if ms >= min_utc_ms {
                let zoned = ts.to_zoned(tz.clone());
                if zoned.datetime() == civil_dt && cron_matches_at(&cron, &tz, ts)? {
                    return Ok(Some(ms));
                }
            }
        }
        cursor = matched;
        inclusive = false;
    }
    Ok(None)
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

pub(crate) fn enqueue_due_all(
    configs: &[CronTaskConfig],
    store: &Store,
    now: i64,
) -> Result<usize> {
    let tasks = compile_tasks(configs)?;
    enqueue_due(&tasks, store, now)
}

pub(super) async fn run(
    configs: &[CronTaskConfig],
    store: &Store,
    shutdown: CancellationToken,
) -> Result<()> {
    let tasks = compile_tasks(configs)?;
    let mut ticker = tokio::time::interval(Duration::from_secs(10));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return Ok(()),
            _ = ticker.tick() => {}
        }
        if let Err(err) = enqueue_due(&tasks, store, now_ms()) {
            warn!(%err, "could not enqueue due cron tasks");
        }
    }
}

fn enqueue_due(tasks: &[CronTask<'_>], store: &Store, now: i64) -> Result<usize> {
    // Match only the current UTC minute. A skipped local minute never matches,
    // and repeated local minutes have distinct timestamps.
    let scheduled_at_ms = now.div_euclid(MINUTE_MS) * MINUTE_MS;
    let scheduled_at = Timestamp::from_millisecond(scheduled_at_ms)?;
    let mut enqueued = 0;
    let mut static_ids = HashSet::with_capacity(tasks.len());
    for task in tasks {
        static_ids.insert(task.config.id.as_str());
        if task.matches(scheduled_at)? {
            let occurrence = CronOccurrence {
                task_id: task.config.id.clone(),
                scheduled_at_ms,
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
                available_at_ms: Some(scheduled_at_ms),
            })?);
        }
    }
    for dyn_task in store.list_scheduled_cron_tasks(false, None)? {
        if static_ids.contains(dyn_task.task_id.as_str()) {
            continue;
        }
        if scheduled_at_ms <= dyn_task.created_at_ms {
            continue;
        }
        if let Some(item_id) = dyn_task.tracked_item_id.as_deref()
            && !store.is_tracked_item_active(item_id)?
        {
            continue;
        }
        let Ok(cron) = parse_five_field_cron(&dyn_task.cron_expr, &dyn_task.task_id) else {
            warn!(task_id = %dyn_task.task_id, "skipping dynamic cron task with invalid expression");
            continue;
        };
        let Ok(tz) = TimeZone::get(&dyn_task.timezone) else {
            warn!(task_id = %dyn_task.task_id, "skipping dynamic cron task with invalid timezone");
            continue;
        };
        if cron_matches_at(&cron, &tz, scheduled_at)? {
            let occurrence = CronOccurrence {
                task_id: dyn_task.task_id.clone(),
                scheduled_at_ms,
            };
            enqueued += usize::from(store.enqueue_wakeup_event(&NewWakeupEvent {
                event_id: occurrence.event_id(),
                source_kind: "timer_task".into(),
                priority: PRIORITY_TIMER_TASK,
                channel: dyn_task.target_channel.clone(),
                chat_id: dyn_task.target_chat_id.clone(),
                coalesce_key: None,
                respect_quiet: false,
                payload_json: serde_json::to_string(&occurrence)?,
                debounce_ms: 0,
                max_coalesce_ms: 0,
                available_at_ms: Some(scheduled_at_ms),
            })?);
        }
    }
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
}
