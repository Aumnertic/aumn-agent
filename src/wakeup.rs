use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tracing::{error, info, warn};

use crate::config::AgentConfig;
use crate::hooks::{HookRunner, WorkerHandoffPayload};
use crate::mailbox::{MainEvent, MainMailbox};
use crate::main_agent::{DirectChatOutcome, MainAgent};
use crate::patrol::is_minute_in_window;
use crate::scheduler::cron::{CronOccurrence, EVENT_PREFIX};
use crate::store::{
    NewWakeupEvent, PRIORITY_OUTBOX, PRIORITY_URGENT_HOOK, PRIORITY_USER_CHAT,
    PRIORITY_WORKER_HANDOFF, Store, WakeupEventRecord, now_ms,
};

const DIRECT_LANE_CAPACITY: usize = 8;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct WakeupUserChatPayload {
    pub channel: String,
    pub chat_id: String,
    pub user_id: String,
    pub text: String,
    pub inbound_update_id: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct StoredWorkerHandoff {
    #[serde(flatten)]
    handoff: WorkerHandoffPayload,
    #[serde(default)]
    urgent: bool,
}

/// Muse-style persistent event-driven dispatcher:
/// - Drives due Bash Hooks (0-Token probes -> Tier-2 Worker -> Tier-3 MainAgent handoff)
/// - Persists and prioritizes `wakeup_events` (Real-time user chat > Urgent hooks/handoffs > Routine hooks)
/// - Respects quiet hours for `respect_quiet = true` routine events
/// - Recovers stale `'processing'` rows after crashes
pub struct WakeupDispatcher {
    cfg: AgentConfig,
    store: Store,
    main_agent: Arc<MainAgent>,
    hook_runner: Arc<HookRunner>,
    direct_lanes: Mutex<HashMap<(String, String), VecDeque<WakeupUserChatPayload>>>,
}

impl WakeupDispatcher {
    pub fn new(
        cfg: AgentConfig,
        store: Store,
        main_agent: Arc<MainAgent>,
        hook_runner: Arc<HookRunner>,
    ) -> Arc<Self> {
        Arc::new(Self {
            cfg,
            store,
            main_agent,
            hook_runner,
            direct_lanes: Mutex::new(HashMap::new()),
        })
    }

    pub fn is_in_quiet_hours(&self) -> bool {
        let Ok(tz) = jiff::tz::TimeZone::get(&self.cfg.timezone) else {
            return false;
        };
        let now_zoned = jiff::Timestamp::now().to_zoned(tz);
        let current_mins = i32::from(now_zoned.hour()) * 60 + i32::from(now_zoned.minute());
        is_minute_in_window(
            current_mins,
            &self.cfg.patrol.quiet_hours_start,
            &self.cfg.patrol.quiet_hours_end,
        )
    }

    pub fn enqueue_user_chat(&self, payload: &WakeupUserChatPayload) -> Result<bool> {
        let event_id = match payload.inbound_update_id {
            Some(uid) => format!("user:{}:{uid}", payload.channel),
            None => format!("user:{}:{}", payload.channel, uuid::Uuid::now_v7().simple()),
        };
        self.store.enqueue_wakeup_event(&NewWakeupEvent {
            event_id,
            source_kind: "user_chat".into(),
            priority: PRIORITY_USER_CHAT,
            channel: Some(payload.channel.clone()),
            chat_id: Some(payload.chat_id.clone()),
            coalesce_key: None,
            respect_quiet: false,
            payload_json: serde_json::to_string(payload)?,
            debounce_ms: 0,
            max_coalesce_ms: 0,
            available_at_ms: None,
        })
    }

    pub fn active_direct_lane_count(&self) -> usize {
        self.direct_lanes
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    fn dispatch_direct_control(self: &Arc<Self>, payload: WakeupUserChatPayload) {
        let key = (payload.channel.clone(), payload.chat_id.clone());
        {
            let mut lanes = self.direct_lanes.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(queue) = lanes.get_mut(&key) {
                if queue.len() >= DIRECT_LANE_CAPACITY {
                    drop(lanes);
                    if let Some(uid) = payload.inbound_update_id {
                        let _ = self
                            .store
                            .release_inbound_update_claim(&payload.channel, uid);
                    } else if let Err(err) = self.enqueue_user_chat(&payload) {
                        warn!(?err, "failed overflowing synthetic direct event to wakeup_events");
                    }
                    return;
                }
                queue.push_back(payload);
                return;
            }
            lanes.insert(key.clone(), VecDeque::new());
        }

        let dispatcher = Arc::clone(self);
        tokio::spawn(async move {
            let mut current = payload;
            loop {
                match dispatcher
                    .main_agent
                    .handle_direct_user_chat(
                        current.channel.clone(),
                        current.chat_id.clone(),
                        current.user_id.clone(),
                        current.text.clone(),
                        current.inbound_update_id,
                    )
                    .await
                {
                    Ok(DirectChatOutcome::Handled) => {}
                    Ok(DirectChatOutcome::RerouteToAgentLane) => {
                        if let Err(err) = dispatcher.enqueue_user_chat(&current) {
                            error!(?err, "failed rerouting unmatched direct event to agent lane");
                            if let Some(uid) = current.inbound_update_id
                                && dispatcher
                                    .store
                                    .is_inbound_update_pending_and_claimed(&current.channel, uid)
                                    .unwrap_or(false)
                            {
                                let _ = dispatcher
                                    .store
                                    .fail_inbound_attempt(&current.channel, uid, 6);
                            }
                        }
                    }
                    Err(err) => {
                        error!(?err, "MainAgent failed handling direct control event");
                        if let Some(uid) = current.inbound_update_id {
                            if dispatcher
                                .store
                                .is_inbound_update_pending_and_claimed(&current.channel, uid)
                                .unwrap_or(false)
                            {
                                let _ = dispatcher
                                    .store
                                    .fail_inbound_attempt(&current.channel, uid, 6);
                            } else if dispatcher
                                .store
                                .inbound_update_status(&current.channel, uid)
                                .ok()
                                .flatten()
                                .as_deref()
                                == Some("done")
                            {
                                let outbox_id =
                                    format!("outbox_reply_{}_{uid}", current.channel);
                                if dispatcher.store.is_outbox_pending(&outbox_id).unwrap_or(false)
                                {
                                    let _ = dispatcher.store.enqueue_wakeup_event(
                                        &NewWakeupEvent::outbox_delivery(&outbox_id, None),
                                    );
                                }
                            }
                        }
                    }
                }
                let next = {
                    let mut lanes = dispatcher
                        .direct_lanes
                        .lock()
                        .unwrap_or_else(|e| e.into_inner());
                    match lanes.get_mut(&key).and_then(VecDeque::pop_front) {
                        Some(item) => Some(item),
                        None => {
                            lanes.remove(&key);
                            None
                        }
                    }
                };
                dispatcher.store.notify_inbound_progress();
                match next {
                    Some(item) => current = item,
                    None => break,
                }
            }
        });
    }

    pub fn enqueue_mailbox_event(self: &Arc<Self>, event: MainEvent) -> Result<()> {
        match event {
            MainEvent::UserChat {
                channel,
                chat_id,
                user_id,
                text,
                inbound_update_id,
            } => {
                if self.store.is_direct_inbound_chat_event(
                    &channel,
                    &chat_id,
                    &text,
                    inbound_update_id,
                ) {
                    self.dispatch_direct_control(WakeupUserChatPayload {
                        channel,
                        chat_id,
                        user_id,
                        text,
                        inbound_update_id,
                    });
                } else {
                    self.enqueue_user_chat(&WakeupUserChatPayload {
                        channel,
                        chat_id,
                        user_id,
                        text,
                        inbound_update_id,
                    })?;
                }
            }
            MainEvent::OutboxReady { delivery_id } => {
                self.store
                    .enqueue_wakeup_event(&NewWakeupEvent::outbox_delivery(&delivery_id, None))?;
            }
            other => {
                let main = Arc::clone(&self.main_agent);
                tokio::spawn(async move {
                    if let Err(err) = main.handle_event(other).await {
                        error!(?err, "MainAgent failed handling bridged mailbox event");
                    }
                });
            }
        }
        Ok(())
    }

    pub async fn run_loop(
        self: Arc<Self>,
        mut mailbox: MainMailbox,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let recovered = self.store.mark_stale_processing_on_startup(now_ms())?;
        if recovered > 0 {
            info!(recovered, "recovered interrupted wakeup_events on startup");
        }
        let recovered_sched = self
            .store
            .recover_scheduled_occurrences_and_reports(now_ms())?;
        if recovered_sched > 0 {
            info!(
                recovered_sched,
                "recovered scheduled job occurrences and reports on startup"
            );
        }

        if self.cfg.hooks.enabled {
            self.hook_runner.seed_builtin_hooks()?;
            let runner = Arc::clone(&self.hook_runner);
            let sd = shutdown.clone();
            tokio::spawn(async move {
                // Recovery can send more reminders than fit in the mailbox.
                tokio::select! {
                    _ = sd.cancelled() => return,
                    result = runner.recover_startup_reminders_if_enabled() => {
                        if let Err(err) = result {
                            warn!(?err, "startup reminder recovery failed");
                        }
                    }
                }
                run_hook_poller(runner, sd).await;
            });
        }

        let mut tasks = JoinSet::new();
        let mut tick = tokio::time::interval(Duration::from_millis(250));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            while let Ok(ev) = mailbox.try_recv() {
                if let Err(err) = self.enqueue_mailbox_event(ev) {
                    warn!(?err, "failed to enqueue mailbox event into wakeup_events");
                }
            }
            self.recover_non_telegram_inbound_messages();

            while tasks.len() < 8 {
                let now = now_ms();
                let quiet = self.is_in_quiet_hours();
                let min_prio = (tasks.len() >= 6).then_some(PRIORITY_OUTBOX);
                let Some(record) = self
                    .store
                    .claim_next_wakeup_event_with_min_priority(now, quiet, 90_000, min_prio)?
                else {
                    break;
                };
                let dispatcher = Arc::clone(&self);
                tasks.spawn(async move {
                    dispatcher.process_wakeup_event(record).await;
                });
            }

            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                Some(res) = tasks.join_next(), if !tasks.is_empty() => {
                    if let Err(err) = res {
                        error!(?err, "wakeup task panicked");
                    }
                }
                ev = mailbox.recv() => {
                    match ev {
                        Some(event) => {
                            if let Err(err) = self.enqueue_mailbox_event(event) {
                                warn!(?err, "failed to enqueue mailbox event into wakeup_events");
                            }
                        }
                        None => break,
                    }
                }
                _ = self.store.wakeup_notified() => {}
                _ = self.store.inbound_advanced() => {}
                _ = tick.tick() => {}
            }
        }

        while let Some(res) = tasks.join_next().await {
            if let Err(err) = res {
                error!(?err, "wakeup task panicked during shutdown");
            }
        }
        Ok(())
    }

    fn recover_non_telegram_inbound_messages(self: &Arc<Self>) {
        let non_tg: Vec<String> = self
            .main_agent
            .channels_ref()
            .enabled_channel_names()
            .filter(|&name| name != "telegram")
            .map(str::to_owned)
            .collect();
        for ch_name in non_tg {
            match self.store.claim_unclaimed_inbound_messages(&ch_name) {
                Ok(reclaimed) => {
                    for rec in reclaimed {
                        let ev = MainEvent::UserChat {
                            channel: rec.channel.clone(),
                            chat_id: rec.chat_id,
                            user_id: rec.user_id,
                            text: rec.payload_text,
                            inbound_update_id: Some(rec.update_id),
                        };
                        if let Err(err) = self.enqueue_mailbox_event(ev) {
                            let _ = self
                                .store
                                .release_inbound_update_claim(&rec.channel, rec.update_id);
                            warn!(?err, "failed recovering non-Telegram inbound message");
                        }
                    }
                }
                Err(err) => {
                    warn!(channel = %ch_name, ?err, "failed claiming non-Telegram inbound messages");
                }
            }
        }
    }

    pub async fn process_one_due_for_test(&self, now: i64, in_quiet_hours: bool) -> Result<bool> {
        let Some(record) = self
            .store
            .claim_next_wakeup_event(now, in_quiet_hours, 90_000)?
        else {
            return Ok(false);
        };
        self.process_wakeup_event(record).await;
        Ok(true)
    }

    async fn process_wakeup_event(&self, record: WakeupEventRecord) {
        let Some(token) = record.claim_token.clone() else {
            return;
        };
        let store = self.store.clone();
        let event_id = record.event_id.clone();
        let renew_token = token.clone();
        let renew_handle = tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            interval.tick().await;
            loop {
                interval.tick().await;
                if !store
                    .renew_wakeup_claim(&event_id, &renew_token, 90_000)
                    .unwrap_or(false)
                {
                    break;
                }
            }
        });

        let result = self.execute_wakeup_record(&record).await;
        renew_handle.abort();

        match result {
            Ok(()) => {
                let still_pending_outbox = if record.source_kind == "outbox_delivery" {
                    serde_json::from_str::<serde_json::Value>(&record.payload_json)
                        .ok()
                        .and_then(|v| {
                            v.get("delivery_id")
                                .and_then(|id| id.as_str())
                                .map(str::to_owned)
                        })
                        .is_some_and(|did| self.store.is_outbox_pending(&did).unwrap_or(false))
                } else {
                    false
                };
                let deferred_until = if record
                    .event_id
                    .starts_with(crate::store::JOB_DELIVERY_EVENT_PREFIX)
                {
                    let occ_id = serde_json::from_str::<serde_json::Value>(&record.payload_json)
                        .ok()
                        .and_then(|v| {
                            v.get("occurrence_id")
                                .and_then(|id| id.as_str())
                                .map(str::to_owned)
                        })
                        .or_else(|| {
                            record
                                .event_id
                                .strip_prefix(crate::store::JOB_DELIVERY_EVENT_PREFIX)
                                .map(str::to_owned)
                        });
                    occ_id.and_then(|oid| {
                        self.store
                            .scheduled_report_defer_until(&oid)
                            .ok()
                            .flatten()
                    })
                } else if record
                    .event_id
                    .starts_with(crate::store::PROACTIVITY_DELIVERY_EVENT_PREFIX)
                {
                    let rep_id = serde_json::from_str::<serde_json::Value>(&record.payload_json)
                        .ok()
                        .and_then(|v| {
                            v.get("report_id")
                                .and_then(|id| id.as_str())
                                .map(str::to_owned)
                        })
                        .or_else(|| {
                            record
                                .event_id
                                .strip_prefix(crate::store::PROACTIVITY_DELIVERY_EVENT_PREFIX)
                                .map(str::to_owned)
                        });
                    rep_id.and_then(|rid| {
                        self.store
                            .proactivity_report_defer_until(&rid)
                            .ok()
                            .flatten()
                    })
                } else if let Some(run_id) = record.event_id.strip_prefix("handoff:") {
                    self.store
                        .proactivity_report_defer_until(&format!("hook_handoff_{run_id}"))
                        .ok()
                        .flatten()
                } else {
                    None
                };
                if let Some(until_ms) = deferred_until {
                    let _ = self.store.defer_wakeup_event_exact(
                        &record.event_id,
                        &token,
                        until_ms,
                    );
                } else if still_pending_outbox {
                    let _ = self.store.defer_wakeup_event(
                        &record.event_id,
                        &token,
                        now_ms().saturating_add(1_000),
                    );
                } else if let Err(err) = self.store.complete_wakeup_event(&record.event_id, &token)
                {
                    warn!(event_id = %record.event_id, %err, "failed to mark wakeup_event done");
                }
            }
            Err(err) => {
                if let Some(busy) = err.downcast_ref::<crate::main_agent::OutboxLeaseBusyError>() {
                    warn!(
                        event_id = %record.event_id,
                        delivery_id = %busy.delivery_id,
                        until_ms = busy.until_ms,
                        "outbox delivery leased; deferring wakeup"
                    );
                    let _ = self.store.defer_wakeup_event(
                        &record.event_id,
                        &token,
                        busy.until_ms.saturating_add(50),
                    );
                    return;
                }
                warn!(event_id = %record.event_id, source = %record.source_kind, %err, "wakeup_event failed");
                let max_attempts = if record.source_kind == "user_chat" {
                    serde_json::from_str::<WakeupUserChatPayload>(&record.payload_json)
                        .ok()
                        .and_then(|p| p.inbound_update_id.map(|uid| (p.channel, uid)))
                        .and_then(|(ch, uid)| self.store.is_inbound_update_pending(&ch, uid).ok())
                        .map_or(5, |still_pending| if still_pending { i64::MAX } else { 1 })
                } else if let Some(occ_id) = record
                    .event_id
                    .strip_prefix(crate::store::JOB_WORKER_EVENT_PREFIX)
                {
                    self.store
                        .scheduled_worker_max_retries(occ_id)
                        .ok()
                        .flatten()
                        .unwrap_or(3)
                        .max(1)
                } else {
                    5
                };
                let _ = self.store.fail_wakeup_event(
                    &record.event_id,
                    &token,
                    &format!("{err:#}"),
                    max_attempts,
                );
            }
        }
    }

    async fn execute_wakeup_record(&self, record: &WakeupEventRecord) -> Result<()> {
        match record.source_kind.as_str() {
            "user_chat" => {
                let payload: WakeupUserChatPayload = serde_json::from_str(&record.payload_json)?;
                self.main_agent
                    .handle_event(MainEvent::UserChat {
                        channel: payload.channel,
                        chat_id: payload.chat_id,
                        user_id: payload.user_id,
                        text: payload.text,
                        inbound_update_id: payload.inbound_update_id,
                    })
                    .await
            }
            "hook_wake" => {
                if let Some(handoff) = self
                    .hook_runner
                    .verify_hook_wake(&record.payload_json)
                    .await?
                {
                    let (mut channel, mut chat_id) =
                        (record.channel.clone(), record.chat_id.clone());
                    if let Ok(Some(hook)) = self.store.get_hook(&handoff.hook_name) {
                        if !hook.enabled && !handoff.is_circuit_breaker_alert {
                            return Ok(());
                        }
                        if channel.is_none() {
                            channel = hook.target_channel;
                        }
                        if chat_id.is_none() {
                            chat_id = hook.target_chat_id;
                        }
                    }
                    self.store.enqueue_wakeup_event(&NewWakeupEvent {
                        event_id: format!("handoff:{}", handoff.run_id),
                        source_kind: "worker_handoff".into(),
                        priority: PRIORITY_WORKER_HANDOFF,
                        channel,
                        chat_id,
                        coalesce_key: None,
                        respect_quiet: false,
                        payload_json: serde_json::to_string(&StoredWorkerHandoff {
                            handoff,
                            urgent: record.priority >= PRIORITY_URGENT_HOOK,
                        })?,
                        debounce_ms: 0,
                        max_coalesce_ms: 0,
                        available_at_ms: None,
                    })?;
                }
                Ok(())
            }
            "worker_handoff"
                if record
                    .event_id
                    .starts_with(crate::store::PROACTIVITY_DELIVERY_EVENT_PREFIX) =>
            {
                let report_id = serde_json::from_str::<serde_json::Value>(&record.payload_json)
                    .ok()
                    .and_then(|v| {
                        v.get("report_id")
                            .and_then(|id| id.as_str())
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        record
                            .event_id
                            .strip_prefix(crate::store::PROACTIVITY_DELIVERY_EVENT_PREFIX)
                            .map(str::to_owned)
                    })
                    .ok_or_else(|| anyhow::anyhow!("proactivity_delivery missing report_id"))?;
                self.main_agent.deliver_proactivity_report(&report_id).await
            }
            "worker_handoff"
                if record
                    .event_id
                    .starts_with(crate::store::JOB_DELIVERY_EVENT_PREFIX) =>
            {
                let occ_id = serde_json::from_str::<serde_json::Value>(&record.payload_json)
                    .ok()
                    .and_then(|v| {
                        v.get("occurrence_id")
                            .and_then(|id| id.as_str())
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        record
                            .event_id
                            .strip_prefix(crate::store::JOB_DELIVERY_EVENT_PREFIX)
                            .map(str::to_owned)
                    })
                    .ok_or_else(|| anyhow::anyhow!("job_delivery missing occurrence_id"))?;
                self.main_agent.deliver_scheduled_job_report(&occ_id).await
            }
            "worker_handoff" => {
                let StoredWorkerHandoff { handoff, urgent } =
                    serde_json::from_str(&record.payload_json)?;
                let mut channel = record.channel.clone();
                let mut chat_id = record.chat_id.clone();
                if let Ok(Some(hook)) = self.store.get_hook(&handoff.hook_name) {
                    if !hook.enabled && !handoff.is_circuit_breaker_alert {
                        return Ok(());
                    }
                    if channel.is_none() {
                        channel = hook.target_channel;
                    }
                    if chat_id.is_none() {
                        chat_id = hook.target_chat_id;
                    }
                }
                self.main_agent
                    .deliver_worker_handoff_with_urgency(
                        channel.as_deref(),
                        chat_id.as_deref(),
                        handoff,
                        urgent || record.priority >= PRIORITY_URGENT_HOOK,
                    )
                    .await
            }
            "outbox_delivery" => {
                let val: serde_json::Value = serde_json::from_str(&record.payload_json)?;
                let delivery_id = val["delivery_id"]
                    .as_str()
                    .ok_or_else(|| anyhow::anyhow!("outbox_delivery missing delivery_id"))?;
                self.main_agent.deliver_outbox_strict(delivery_id).await
            }
            "timer_task"
                if record
                    .event_id
                    .starts_with(crate::store::JOB_WORKER_EVENT_PREFIX) =>
            {
                let occ_id = serde_json::from_str::<serde_json::Value>(&record.payload_json)
                    .ok()
                    .and_then(|v| {
                        v.get("occurrence_id")
                            .and_then(|id| id.as_str())
                            .map(str::to_owned)
                    })
                    .or_else(|| {
                        record
                            .event_id
                            .strip_prefix(crate::store::JOB_WORKER_EVENT_PREFIX)
                            .map(str::to_owned)
                    })
                    .ok_or_else(|| anyhow::anyhow!("job_worker missing occurrence_id"))?;
                self.main_agent.run_scheduled_job_worker(&occ_id).await
            }
            "timer_task" if record.event_id.starts_with(EVENT_PREFIX) => {
                let occurrence: CronOccurrence = serde_json::from_str(&record.payload_json)?;
                anyhow::ensure!(
                    record.event_id == occurrence.event_id(),
                    "cron occurrence id mismatch"
                );
                if let Some(task) = occurrence.configured_task(&self.cfg.scheduler)? {
                    self.main_agent.run_cron_task(task, &occurrence).await?;
                } else if let Some(dyn_task) =
                    occurrence.dynamic_task(&self.cfg.scheduler, &self.store)?
                {
                    self.main_agent
                        .run_dynamic_cron_task(&dyn_task, &occurrence)
                        .await?;
                }
                Ok(())
            }
            "timer_task"
                if record
                    .event_id
                    .starts_with(crate::store::PROACTIVE_RESEARCH_EVENT_PREFIX) =>
            {
                crate::proactive_research::execute_proactive_research_wakeup(
                    &self.cfg,
                    &self.store,
                    &self.main_agent,
                    record,
                )
                .await
            }
            "timer_task" if record.event_id.starts_with(crate::tracking::RESEARCH_EVENT_PREFIX) => {
                crate::tracking::execute_tracking_research_wakeup(
                    &self.cfg,
                    &self.store,
                    &self.main_agent,
                    record,
                )
                .await
            }
            "timer_task" => {
                let val: serde_json::Value = serde_json::from_str(&record.payload_json)?;
                let title = val["title"].as_str().unwrap_or("定时任务").to_string();
                let summary = val["summary"].as_str().unwrap_or_default().to_string();
                self.main_agent
                    .deliver_worker_handoff(
                        record.channel.as_deref(),
                        record.chat_id.as_deref(),
                        WorkerHandoffPayload {
                            hook_name: title,
                            run_id: record.event_id.clone(),
                            summary,
                            created_proposals: Vec::new(),
                            is_circuit_breaker_alert: false,
                        },
                    )
                    .await
            }
            other => anyhow::bail!("unsupported wakeup_events source_kind `{other}`"),
        }
    }
}

async fn run_hook_poller(runner: Arc<HookRunner>, shutdown: CancellationToken) {
    let mut ticker = tokio::time::interval(Duration::from_secs(1));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = ticker.tick() => {}
        }

        let due = match runner.store_ref().list_due_hooks(now_ms()) {
            Ok(list) => list,
            Err(err) => {
                warn!(?err, "failed listing due hooks");
                continue;
            }
        };
        for hook in due {
            if crate::hooks::hook_schedule_disabled(runner.cfg_ref(), &hook.name).is_some() {
                continue;
            }
            let Some(guard) = runner.try_acquire_in_flight(&hook.name) else {
                continue;
            };
            let runner_bg = Arc::clone(&runner);
            let name = hook.name.clone();
            tokio::spawn(async move {
                let _guard = guard;
                if let Err(err) = runner_bg.run_hook_once(&name, true).await {
                    warn!(hook = %name, %err, "hook poll execution failed");
                }
            });
        }
    }
}
