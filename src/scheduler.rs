pub(crate) mod cron;
pub use cron::validate_and_next_occurrence_ms;

use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use rig_agent::AgentBuilder;
use rig_core::completion::OnUnsupported;
use tokio_util::sync::CancellationToken;
use tracing::{debug, info, warn};

use crate::cal_client::CalClient;
use crate::channels::telegram::TelegramChannel;
use crate::config::AgentConfig;
use crate::inbox_client::http_status;
use crate::mailbox::{BriefingKind, MailboxSender, MainEvent};
use crate::main_agent::StoredChatReply;
use crate::memory::MemorySystem;
use crate::memory::archivist::MemoryArchivist;
use crate::patrol::parse_hhmm_minutes;
use crate::store::{BriefingReceipt, DigestItem, Store, now_ms};
use crate::subagents::providers::ModelRegistry;
use crate::tools::format_ms_in_tz;

const REMINDER_RETRY_STALE_MS: i64 = 45_000;

/// Handles daily `08:30` morning briefings, `21:30` evening digests, and two-phase crash-safe
/// reminders (`pending` claimed here -> marked `sent` by `MainAgent` only after Telegram send succeeds).
pub struct Scheduler {
    cfg: AgentConfig,
    store: Store,
    cal: CalClient,
    models: ModelRegistry,
    mailbox_tx: MailboxSender,
    memory: Arc<MemorySystem>,
    archivist: MemoryArchivist,
    archive_slot: Arc<tokio::sync::Mutex<()>>,
}

impl Scheduler {
    pub fn new(
        cfg: AgentConfig,
        store: Store,
        cal: CalClient,
        models: ModelRegistry,
        mailbox_tx: MailboxSender,
    ) -> Arc<Self> {
        let memory = Arc::new(MemorySystem::new(cfg.memory.clone(), store.clone()));
        Self::with_memory(cfg, store, cal, models, mailbox_tx, memory)
    }

    pub fn with_memory(
        cfg: AgentConfig,
        store: Store,
        cal: CalClient,
        models: ModelRegistry,
        mailbox_tx: MailboxSender,
        memory: Arc<MemorySystem>,
    ) -> Arc<Self> {
        let archivist =
            MemoryArchivist::new(cfg.clone(), memory.clone(), store.clone(), models.clone());
        Arc::new(Self {
            cfg,
            store,
            cal,
            models,
            mailbox_tx,
            memory,
            archivist,
            archive_slot: Arc::default(),
        })
    }

    pub fn spawn_background_loop(self: &Arc<Self>, shutdown: CancellationToken) {
        if !self.cfg.scheduler.enabled {
            info!("Scheduler disabled in config");
            return;
        }
        {
            let sched = Arc::clone(self);
            let shutdown = shutdown.clone();
            tokio::spawn(async move {
                if let Err(err) = cron::run(
                    &sched.cfg,
                    &sched.store,
                    shutdown,
                )
                .await
                {
                    warn!(%err, "could not start cron scheduler");
                }
            });
        }

        let sched = Arc::clone(self);
        tokio::spawn(async move {
            // Immediate startup pass with `stale_after_ms = 0` so any `pending` reminder interrupted
            // by a restart is immediately re-dispatched! When hooks are enabled, startup reminder
            // recovery is gated on `cal-reminders.enabled`.
            let should_recover_startup = if !sched.cfg.hooks.enabled {
                true
            } else {
                sched
                    .store
                    .get_hook("cal-reminders")
                    .ok()
                    .flatten()
                    .is_some_and(|hook| hook.enabled)
            };
            if should_recover_startup
                && let Err(err) = sched.check_due_reminders_with_stale(now_ms(), 0).await
            {
                warn!(?err, "initial startup reminder recovery error");
            }

            let mut ticker =
                tokio::time::interval(Duration::from_secs(sched.cfg.scheduler.tick_secs.max(10)));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

            loop {
                tokio::select! {
                    biased;
                    _ = shutdown.cancelled() => return,
                    _ = ticker.tick() => {}
                }

                if let Err(err) = sched.tick_once().await {
                    warn!(?err, "Scheduler tick error");
                }
            }
        });
    }

    pub fn enqueue_due_cron_at(&self, now_ms: i64) -> Result<usize> {
        if !self.cfg.scheduler.enabled {
            return Ok(0);
        }
        let enqueued = cron::enqueue_due_all(
            &self.cfg.scheduler.cron_tasks,
            &self.cfg.timezone,
            &self.store,
            now_ms,
        )?;
        crate::tools::schedule::refresh_existing_schedule_projections(&self.store, &self.cfg);
        Ok(enqueued)
    }

    pub async fn tick_once(&self) -> Result<()> {
        if self.cfg.memory.enabled
            && let Ok(slot) = Arc::clone(&self.archive_slot).try_lock_owned()
        {
            let archivist = self.archivist.clone();
            tokio::spawn(async move {
                let _slot = slot;
                if let Err(err) = archivist.run_if_due().await {
                    warn!(%err, "memory archivist failed");
                }
            });
        }
        let now = now_ms();
        if !self.cfg.hooks.enabled {
            self.check_due_reminders(now).await?;
        } else if self
            .store
            .get_hook("cal-reminders")?
            .is_some_and(|hook| hook.enabled)
        {
            let cutoff = now - REMINDER_RETRY_STALE_MS;
            if self.store.has_stale_reminder_claim(cutoff)? {
                self.collect_due_reminders(now, |key, version, trigger| {
                    self.store
                        .reclaim_reminder(key, version, trigger, now, cutoff)
                })
                .await?;
            }
        }
        if let Err(err) =
            crate::proactive_research::enqueue_proactive_research_if_due(&self.cfg, &self.store, now)
        {
            warn!(%err, "proactive research heartbeat enqueue failed");
        }
        self.check_daily_briefings_at(jiff::Timestamp::now()).await?;
        Ok(())
    }

    pub fn enqueue_proactive_research_at(&self, now_ms: i64) -> Result<bool> {
        crate::proactive_research::enqueue_proactive_research_if_due(&self.cfg, &self.store, now_ms)
    }

    pub async fn check_due_reminders(&self, current_ms: i64) -> Result<usize> {
        self.check_due_reminders_with_stale(current_ms, REMINDER_RETRY_STALE_MS)
            .await
    }

    pub async fn check_due_reminders_with_stale(
        &self,
        current_ms: i64,
        stale_after_ms: i64,
    ) -> Result<usize> {
        self.collect_due_reminders(current_ms, |key, version, trigger| {
            self.store
                .try_claim_reminder(key, version, trigger, current_ms, stale_after_ms)
        })
        .await
    }

    async fn collect_due_reminders(
        &self,
        current_ms: i64,
        claim: impl Fn(&str, i64, i64) -> Result<bool>,
    ) -> Result<usize> {
        if !self.cfg.cal.enabled {
            return Ok(0);
        }
        let mut fired = 0usize;
        let mut only_default_leads = false;
        match self.cal.due_reminders(0, true).await {
            Ok(reminders) => {
                only_default_leads = true;
                for reminder in reminders {
                    let claim_key = if reminder.key.is_empty() {
                        reminder.id.as_str()
                    } else {
                        reminder.key.as_str()
                    };
                    if reminder.trigger_at_ms <= current_ms
                        && claim(claim_key, reminder.version, reminder.trigger_at_ms)?
                    {
                        self.mailbox_tx
                            .send(MainEvent::CalReminderDue { reminder })
                            .await?;
                        fired += 1;
                    }
                }
            }
            Err(error) if http_status(&error) == Some(reqwest::StatusCode::NOT_FOUND) => {}
            Err(error) => {
                warn!(%error, "aumn-cal reminder probe failed");
                return Ok(0);
            }
        }
        let horizon_ms = current_ms + 24 * 3_600_000;
        let events = match self
            .cal
            .list_events(current_ms - 5 * 60_000, horizon_ms, Some(&["confirmed"]))
            .await
        {
            Ok(list) => list,
            Err(err) => {
                debug!(?err, "skipping reminder check (aumn-cal unreachable)");
                return Ok(fired);
            }
        };

        for ev in events {
            if only_default_leads && !ev.reminders_minutes.is_empty() {
                continue;
            }
            let leads = if ev.reminders_minutes.is_empty() {
                self.cfg.scheduler.default_reminder_lead_mins.clone()
            } else {
                ev.reminders_minutes.clone()
            };
            let claim_key = if ev.rrule.is_some() {
                format!("{}:{}", ev.id, ev.start_at_ms)
            } else {
                ev.id.clone()
            };

            for lead_min in leads {
                let trigger_at_ms = ev.start_at_ms - lead_min * 60_000;
                if current_ms >= trigger_at_ms && current_ms <= ev.start_at_ms + 5 * 60_000 {
                    let claimed = claim(&claim_key, ev.version, trigger_at_ms)?;
                    if claimed {
                        let remaining_mins = ((ev.start_at_ms - current_ms) / 60_000).max(0);
                        self.mailbox_tx
                            .send(MainEvent::ReminderDue {
                                event: Box::new(ev.clone()),
                                trigger_at_ms,
                                lead_minutes: remaining_mins,
                            })
                            .await?;
                        fired += 1;
                    }
                }
            }
        }
        Ok(fired)
    }

    async fn check_daily_briefings_at(&self, now_ts: jiff::Timestamp) -> Result<()> {
        let Ok(tz) = jiff::tz::TimeZone::get(&self.cfg.timezone) else {
            warn!(tz = %self.cfg.timezone, "invalid scheduler timezone; skipping daily briefings");
            return Ok(());
        };
        let zoned = now_ts.to_zoned(tz.clone());
        let today = zoned.date();
        let now_epoch_ms = now_ts.as_millisecond();

        for (kind, scheduled) in [
            (
                BriefingKind::Morning,
                &self.cfg.scheduler.morning_briefing_time,
            ),
            (
                BriefingKind::Evening,
                &self.cfg.scheduler.evening_briefing_time,
            ),
        ] {
            let Some(target_mins) = parse_hhmm_minutes(scheduled) else {
                continue;
            };
            let h = (target_mins / 60) as i8;
            let m = (target_mins % 60) as i8;
            // Check yesterday (for late `23:30` windows crossing midnight) and today, resolving
            // DST spring-forward gaps via `to_ambiguous_zoned().compatible()` so a briefing inside
            // a 60-minute spring-forward jump still receives a full 60-minute real-UTC window!
            let candidate_dates = [today.yesterday().ok(), Some(today)];
            for date in candidate_dates.into_iter().flatten() {
                let Ok(target_zoned) = tz.to_ambiguous_zoned(date.at(h, m, 0, 0)).compatible() else {
                    continue;
                };
                let target_ms = target_zoned.timestamp().as_millisecond();
                let date_str = date.to_string();
                if (target_ms..target_ms + 3_600_000).contains(&now_epoch_ms)
                    && self.store.get_kv(kind.last_delivered_key())?.as_deref() != Some(&date_str)
                {
                    self.queue_briefing(kind, date).await?;
                    break;
                }
            }
        }

        Ok(())
    }

    pub async fn generate_briefing(&self, kind: BriefingKind, dry_run: bool) -> Result<String> {
        if dry_run {
            let digest = self.store.fetch_unflushed_digest(30)?;
            let reports = self
                .store
                .briefing_reports(self.briefing_chat_id().as_deref())?;
            return self.render_briefing(kind, &digest, &reports).await;
        }
        let tz = jiff::tz::TimeZone::get(&self.cfg.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
        self.queue_briefing(kind, jiff::Timestamp::now().to_zoned(tz).date())
            .await
    }

    fn briefing_chat_id(&self) -> Option<String> {
        let cfg = &self.cfg.channels.telegram;
        TelegramChannel::resolve_default_chat(cfg, || {
            cfg.allowed_user_ids.iter().copied().find(|&uid| uid > 0)
        })
    }

    async fn queue_briefing(&self, kind: BriefingKind, date: jiff::civil::Date) -> Result<String> {
        let id = format!("outbox_briefing_{kind:?}_{date}");
        if let Some(existing) = self.store.get_outbound_delivery(&id)? {
            return Ok(serde_json::from_str::<StoredChatReply>(&existing.payload_json)?.text);
        }
        let digest = self.store.fetch_available_digest(30)?;
        let chat_id = self.briefing_chat_id();
        let reports = self.store.briefing_reports(chat_id.as_deref())?;
        let text = self.render_briefing(kind, &digest, &reports).await?;
        anyhow::ensure!(!text.is_empty(), "briefing writer returned an empty report");
        let reply = StoredChatReply {
            channel: (!reports.is_empty()).then(|| "telegram".to_owned()),
            chat_id: chat_id.clone(),
            text: format!("{}\n\n{}", kind.title(), text),
            messages: Vec::new(),
            tracked_item_id: None,
            briefing: Some(BriefingReceipt { kind, date }),
            reschedule_prompt: false,
            stopped_calendar_update: None,
        };
        let message = reply.text.clone();
        let delivery = reply.into_outbox(id.clone())?;
        let reserved = if kind == BriefingKind::Evening {
            digest.as_slice()
        } else {
            &[]
        };
        if self
            .store
            .queue_briefing(&delivery, reserved, chat_id.as_deref(), &reports)?
        {
            let _ = self
                .mailbox_tx
                .try_send(MainEvent::OutboxReady { delivery_id: id });
            return Ok(message);
        }
        let queued = self
            .store
            .get_outbound_delivery(&id)?
            .context("queued briefing missing")?;
        Ok(serde_json::from_str::<StoredChatReply>(&queued.payload_json)?.text)
    }

    async fn render_briefing(
        &self,
        kind: BriefingKind,
        digest_items: &[DigestItem],
        reports: &[crate::store::proactivity::BriefingReport],
    ) -> Result<String> {
        let now = now_ms();
        let cal_end = now + 48 * 3_600_000;
        let events = if self.cfg.cal.enabled {
            self.cal
                .list_events(
                    now - 2 * 3_600_000,
                    cal_end,
                    Some(&["confirmed", "tentative"]),
                )
                .await
                .context("could not read calendar for briefing")?
        } else {
            Vec::new()
        };

        let mut context_doc = format!(
            "简报类型: `{:?}`\n当前时间: `{}` (`{}`)\n\n## 未来 48 小时日程\n",
            kind,
            format_ms_in_tz(now, &self.cfg.timezone),
            self.cfg.timezone
        );
        if !self.cfg.cal.enabled {
            context_doc.push_str("- 日历服务未启用，无法判断日程。\n");
        } else if events.is_empty() {
            context_doc.push_str("- （空）\n");
        } else {
            for ev in &events {
                context_doc.push_str(&format!(
                    "- [{} / {}] {} | {} ~ {} | 地点: {}\n",
                    ev.status,
                    ev.event_kind,
                    ev.title,
                    format_ms_in_tz(ev.start_at_ms, &self.cfg.timezone),
                    format_ms_in_tz(ev.end_at_ms, &self.cfg.timezone),
                    ev.location.as_deref().unwrap_or("-")
                ));
            }
        }

        context_doc.push_str("\n## 今日群聊低打扰缓冲摘要 (digest_buffer)\n");
        if digest_items.is_empty() {
            context_doc.push_str("- （无）\n");
        } else {
            for d in digest_items {
                context_doc.push_str(&format!(
                    "- [重要度={} 群={}] {}\n",
                    d.importance,
                    d.conversation_title.as_deref().unwrap_or("未知会话"),
                    d.summary
                ));
            }
        }

        if !reports.is_empty() {
            context_doc.push_str("\n## 已延迟折叠至本次简报的主动跟进事项\n");
            for report in reports {
                context_doc.push_str(&format!(
                    "- 【{}】（报告生成时间 {}）{}\n",
                    report.title,
                    format_ms_in_tz(report.created_at_ms, &self.cfg.timezone),
                    report.markdown.trim()
                ));
            }
        }

        let model = self.models.worker_model()?;
        let mut preamble = self.cfg.role_prompt("briefing.md");
        self.memory.append_delivery_context(&mut preamble);

        let agent = AgentBuilder::new(model)
            .name("aumn-briefing-writer")
            .preamble(preamble)
            .on_unsupported(OnUnsupported::Ignore)
            .default_max_turns(2)
            .build();

        let resp = agent
            .prompt(context_doc)
            .max_turns(2)
            .run()
            .await
            .context("briefing_writer generation failed")?;

        Ok(resp.output().trim().to_string())
    }
}
