use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use rig_agent::AgentBuilder;
use rig_core::DynModel;
use rig_core::completion::OnUnsupported;
use rig_core::operation::Completion;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};
use uuid::Uuid;

use crate::config::AgentConfig;
use crate::gate::{GateDecision, UrgencyGate};
use crate::hub_client::{
    CalendarEvent, HubClient, HubStreamFrame, InboxEvent, ProposalCalendarRequest, hub_status,
};
use crate::mailbox::{
    ConflictUpdateItem, MailboxSender, MainEvent, PatrolEscalationPayload, UrgentAlertItem,
    wrap_untrusted_background_data,
};
use crate::main_agent::StoredPatrolEscalation;
use crate::store::{
    OutboundDeliveryRecord, PatrolRunRecord, PendingPatrolBatchRecord, Store, now_ms,
};
use crate::subagents::providers::ModelRegistry;
use crate::tools::{InboxContextTool, format_ms_in_tz, parse_flexible_time_ms};

const DEFAULT_PATROL_PROMPT: &str = include_str!("../config/prompts/patrol.md");

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatrolProposalDraft {
    pub title: String,
    #[serde(default)]
    pub category: Option<String>,
    #[serde(default)]
    pub event_kind: Option<String>,
    pub start_at_rfc3339: String,
    pub end_at_rfc3339: String,
    #[serde(default)]
    pub location: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub confidence: Option<f64>,
    #[serde(default)]
    pub source_inbox_id: Option<i64>,
    #[serde(default)]
    pub external_id: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatrolDigestNote {
    pub inbox_event_id: i64,
    #[serde(default)]
    pub conversation_title: Option<String>,
    pub summary: String,
    #[serde(default = "default_importance")]
    pub importance: i64,
}

fn default_importance() -> i64 {
    1
}

/// Strict patrol verdict schema: top-level fields do NOT carry `#[serde(default)]`, so `{}` or
/// incomplete objects fail validation instead of silently advancing the inbox cursor!
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PatrolModelReport {
    pub has_findings: bool,
    pub summary_for_main: String,
    pub urgent_alerts: Vec<UrgentAlertItem>,
    pub proposals: Vec<PatrolProposalDraft>,
    pub conflicts_or_updates: Vec<ConflictUpdateItem>,
    pub digest_notes: Vec<PatrolDigestNote>,
}

impl PatrolModelReport {
    fn add_review(&mut self, review: UrgentAlertItem) {
        self.urgent_alerts.push(review);
        self.has_findings = true;
        self.summary_for_main = "有日程线索需要人工核对，请查看对应消息。".into();
    }

    pub fn should_wake_main(&self) -> bool {
        self.has_findings
            || !self.urgent_alerts.is_empty()
            || !self.proposals.is_empty()
            || !self.conflicts_or_updates.is_empty()
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct PatrolExecutionOutcome {
    pub run_id: String,
    pub trigger_kind: String,
    pub from_event_id: i64,
    pub to_event_id: i64,
    pub events_count: usize,
    pub pages_processed: usize,
    pub has_findings: bool,
    pub would_escalate: bool,
    pub notification_queued: bool,
    pub notification_delivered: bool,
    pub duration_ms: i64,
    pub report: PatrolModelReport,
}

struct BatchMode<'a> {
    consumer_id: &'a str,
    dry_run: bool,
    advance_cursor: bool,
    ack_event_id: Option<i64>,
    enqueue_mailbox: bool,
}

#[derive(Serialize, Deserialize)]
#[serde(untagged)]
enum ProposalReceipt {
    // Older journals store a CalendarEvent directly at each successful ordinal.
    Created(Box<CalendarEvent>),
    Rejected { review: UrgentAlertItem },
}

/// Coordinates:
/// 1. Persistent unidirectional SSE listener + `UrgencyGate` 3s break-glass debouncer;
/// 2. Multi-page race-free `HeartbeatPatrol` batch analyzer with durable outbox-before-ACK.
pub struct PatrolEngine {
    cfg: AgentConfig,
    store: Store,
    hub: HubClient,
    models: ModelRegistry,
    gate: UrgencyGate,
    mailbox_tx: MailboxSender,
    /// Monotonically incremented whenever SSE observes a new event (`1` initially to check startup backlog).
    dirty_seq: AtomicU64,
    /// Last `dirty_seq` confirmed fully drained to `events.is_empty()`.
    handled_seq: AtomicU64,
    /// Event IDs that triggered `BreakGlass`, ensuring urgent alerts behind multi-page backlogs
    /// are fast-tracked immediately and never evaluated twice.
    pending_break_glass_ids: Mutex<BTreeSet<i64>>,
    break_glass_notify: Arc<Notify>,
    run_lock: tokio::sync::Mutex<()>,
}

impl PatrolEngine {
    pub fn new(
        cfg: AgentConfig,
        store: Store,
        hub: HubClient,
        models: ModelRegistry,
        mailbox_tx: MailboxSender,
    ) -> Arc<Self> {
        let gate = UrgencyGate::new(cfg.identity.clone(), store.clone());
        Arc::new(Self {
            cfg,
            store,
            hub,
            models,
            gate,
            mailbox_tx,
            dirty_seq: AtomicU64::new(1),
            handled_seq: AtomicU64::new(0),
            pending_break_glass_ids: Mutex::new(BTreeSet::new()),
            break_glass_notify: Arc::new(Notify::new()),
            run_lock: tokio::sync::Mutex::new(()),
        })
    }

    pub fn notify_external_event_for_test(&self, ev: InboxEvent) {
        self.on_incoming_event(ev);
    }

    pub fn is_idle(&self) -> bool {
        self.handled_seq.load(Ordering::SeqCst) == self.dirty_seq.load(Ordering::SeqCst)
    }

    pub fn spawn_background_loops(self: &Arc<Self>, shutdown: CancellationToken) {
        if !self.cfg.patrol.enabled {
            info!("PatrolEngine disabled in config");
            return;
        }

        let sse_self = Arc::clone(self);
        let sse_shutdown = shutdown.clone();
        tokio::spawn(async move {
            sse_self.run_sse_supervisor(sse_shutdown).await;
        });

        let bg_self = Arc::clone(self);
        let bg_shutdown = shutdown.clone();
        tokio::spawn(async move {
            bg_self.run_break_glass_loop(bg_shutdown).await;
        });

        let hb_self = Arc::clone(self);
        tokio::spawn(async move {
            hb_self.run_heartbeat_loop(shutdown).await;
        });
    }

    async fn run_sse_supervisor(&self, shutdown: CancellationToken) {
        let mut backoff_secs = 1u64;
        loop {
            if shutdown.is_cancelled() {
                return;
            }
            match self
                .hub
                .open_sse_stream(
                    &self.cfg.hub.consumer_id,
                    self.cfg.hub.stream_batch_size,
                    None,
                    false,
                )
                .await
            {
                Ok(mut rx) => {
                    info!(
                        consumer = %self.cfg.hub.consumer_id,
                        "connected to aumn-hub unidirectional SSE stream"
                    );
                    backoff_secs = 1;
                    // Mark dirty once on reconnect so any gap during disconnect is drained!
                    self.dirty_seq.fetch_add(1, Ordering::SeqCst);

                    loop {
                        let next_item = tokio::select! {
                            biased;
                            _ = shutdown.cancelled() => return,
                            item = rx.recv() => item,
                        };
                        match next_item {
                            Some(Ok(HubStreamFrame::Inbox(ev))) => {
                                self.on_incoming_event(*ev);
                            }
                            Some(Ok(HubStreamFrame::CaughtUp { last_event_id })) => {
                                debug!(last_event_id, "SSE stream caught up");
                            }
                            Some(Ok(HubStreamFrame::Ping)) => {}
                            Some(Err(err)) => {
                                warn!(?err, "SSE stream disconnected with error; reconnecting");
                                break;
                            }
                            None => {
                                warn!("SSE stream closed by upstream; reconnecting");
                                break;
                            }
                        }
                    }
                }
                Err(err) => {
                    warn!(
                        ?err,
                        backoff_secs, "failed connecting to aumn-hub SSE; retrying"
                    );
                }
            }

            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
            }
            backoff_secs = (backoff_secs * 2).min(15);
        }
    }

    fn on_incoming_event(&self, ev: InboxEvent) {
        match self.gate.evaluate(&ev) {
            GateDecision::Muted => {
                // Still bump dirty_seq so muted trailing events can have their cursor advanced cleanly.
                self.dirty_seq.fetch_add(1, Ordering::SeqCst);
            }
            GateDecision::DeferToBatch => {
                self.dirty_seq.fetch_add(1, Ordering::SeqCst);
            }
            GateDecision::BreakGlass { reason } => {
                info!(
                    id = ev.id,
                    conv = ?ev.conversation_title,
                    %reason,
                    "UrgencyGate BREAK-GLASS triggered!"
                );
                self.pending_break_glass_ids
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(ev.id);
                self.dirty_seq.fetch_add(1, Ordering::SeqCst);
                self.break_glass_notify.notify_one();
            }
        }
    }

    async fn run_break_glass_loop(&self, shutdown: CancellationToken) {
        let debounce = Duration::from_millis(self.cfg.identity.break_glass_debounce_ms.max(200));
        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = self.break_glass_notify.notified() => {}
            }

            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = tokio::time::sleep(debounce) => {}
            }

            if let Err(err) = self.run_incremental_patrol("break_glass").await {
                error!(?err, "break_glass patrol failed");
            }
        }
    }

    async fn run_heartbeat_loop(&self, shutdown: CancellationToken) {
        let interval = Duration::from_secs(self.cfg.patrol.interval_secs.max(60));
        let mut ticker = tokio::time::interval(interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => return,
                _ = ticker.tick() => {}
            }

            if self.is_in_quiet_hours() {
                debug!("HeartbeatPatrol skipped during quiet hours");
                continue;
            }

            if self.is_idle() {
                debug!("HeartbeatPatrol 0-call short-circuit: dirty_seq == handled_seq");
                continue;
            }

            if let Err(err) = self.run_incremental_patrol("heartbeat").await {
                warn!(?err, "heartbeat patrol run encountered error");
            }
        }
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

    /// Serialize one journal or page at a time. Check the SSE urgency queue
    /// between pages, including when a heartbeat started the backlog drain.
    pub async fn run_incremental_patrol(
        &self,
        trigger_kind: &str,
    ) -> Result<Option<PatrolExecutionOutcome>> {
        let page_limit = self.cfg.patrol.max_batch_events.max(1);
        let consumer = self.cfg.hub.consumer_id.as_str();
        let mut total: Option<PatrolExecutionOutcome> = None;

        loop {
            let _guard = self.run_lock.lock().await;
            let next = if let Some(pending) = self
                .store
                .list_pending_patrol_batches(consumer)?
                .into_iter()
                .next()
            {
                self.execute_persisted_batch(pending).await?
            } else {
                let seq_snapshot = self.dirty_seq.load(Ordering::SeqCst);
                let cursor = self.hub.get_cursor(consumer).await?;
                self.forget_acknowledged(consumer, cursor.last_event_id)?;
                let mut page = self
                    .hub
                    .search_inbox(
                        None,
                        None,
                        None,
                        Some(cursor.last_event_id),
                        None,
                        page_limit,
                    )
                    .await?;
                page.sort_by_key(|ev| ev.id);
                let Some(page_max) = page.last().map(|ev| ev.id) else {
                    if self.dirty_seq.load(Ordering::SeqCst) == seq_snapshot {
                        self.handled_seq.store(seq_snapshot, Ordering::SeqCst);
                        break;
                    }
                    continue;
                };
                let fast_tracked = self.store.fast_tracked_ids(consumer)?;
                let urgent = self
                    .urgent_events_after(page_max, &fast_tracked, page_limit)
                    .await?;
                let (kind, events, ack) = if urgent.is_empty() {
                    page.retain(|ev| !fast_tracked.contains(&ev.id));
                    if page.is_empty() {
                        self.acknowledge(consumer, page_max).await?;
                        if let Some(out) = total.as_mut() {
                            out.to_event_id = out.to_event_id.max(page_max);
                        }
                        continue;
                    }
                    (trigger_kind, page, Some(page_max))
                } else {
                    ("break_glass", urgent, None)
                };
                self.evaluate_events_batch(
                    kind,
                    events,
                    &BatchMode {
                        consumer_id: consumer,
                        dry_run: false,
                        advance_cursor: ack.is_some(),
                        ack_event_id: ack,
                        enqueue_mailbox: true,
                    },
                )
                .await?
            };

            if let Some(out) = total.as_mut() {
                out.pages_processed += next.pages_processed;
                out.events_count += next.events_count;
                out.from_event_id = out.from_event_id.min(next.from_event_id);
                out.to_event_id = out.to_event_id.max(next.to_event_id);
                out.has_findings |= next.has_findings;
                out.would_escalate |= next.would_escalate;
                out.notification_queued |= next.notification_queued;
                out.duration_ms += next.duration_ms;
                out.run_id = next.run_id;
                out.report = next.report;
            } else {
                total = Some(next);
            }
        }
        if let Some(out) = total.as_mut() {
            out.trigger_kind = trigger_kind.to_owned();
        }
        Ok(total)
    }

    async fn urgent_events_after(
        &self,
        page_max: i64,
        fast_tracked: &BTreeSet<i64>,
        limit: usize,
    ) -> Result<Vec<InboxEvent>> {
        let targets: Vec<i64> = self
            .pending_break_glass_ids
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .filter(|id| **id > page_max && !fast_tracked.contains(id))
            .take(limit)
            .copied()
            .collect();
        let mut urgent = Vec::with_capacity(targets.len());
        for id in targets {
            let events = self
                .hub
                .search_inbox(None, None, None, Some(id.saturating_sub(1)), Some(id), 1)
                .await?;
            urgent.extend(events.into_iter().filter(|ev| ev.id == id));
        }
        Ok(urgent)
    }

    /// Replays historical events `[from_id, to_id]` using an ISOLATED replay cursor (`Bug-4`),
    /// NEVER touching production `cfg.hub.consumer_id`!
    pub async fn replay_range(
        &self,
        from_id: i64,
        to_id: i64,
        dry_run: bool,
        rewind_replay_cursor: bool,
        enqueue_mailbox: bool,
    ) -> Result<PatrolExecutionOutcome> {
        let _guard = self.run_lock.lock().await;
        let replay_consumer = format!("{}-replay", self.cfg.hub.consumer_id);

        if rewind_replay_cursor && !dry_run {
            self.store.clear_pending_patrol_batches(&replay_consumer)?;
            self.hub
                .rewind_cursor(&replay_consumer, from_id.saturating_sub(1))
                .await?;
        }

        let mut all_events = Vec::new();
        let mut after = from_id.saturating_sub(1);
        let page_limit = self.cfg.patrol.max_batch_events.max(50);

        loop {
            let mut chunk = self
                .hub
                .search_inbox(None, None, None, Some(after), Some(to_id), page_limit)
                .await?;
            if chunk.is_empty() {
                break;
            }
            chunk.sort_by_key(|e| e.id);
            after = chunk.last().map(|e| e.id).unwrap_or(to_id);
            all_events.extend(chunk);
            if after >= to_id {
                break;
            }
        }

        if all_events.is_empty() {
            anyhow::bail!("no inbox events found in range [{from_id}, {to_id}]");
        }

        self.evaluate_events_batch(
            "manual_replay",
            all_events,
            &BatchMode {
                consumer_id: &replay_consumer,
                dry_run,
                advance_cursor: !dry_run,
                ack_event_id: None,
                enqueue_mailbox: enqueue_mailbox && !dry_run,
            },
        )
        .await
    }

    async fn evaluate_events_batch(
        &self,
        trigger_kind: &str,
        mut events: Vec<InboxEvent>,
        mode: &BatchMode<'_>,
    ) -> Result<PatrolExecutionOutcome> {
        events.sort_by_key(|e| e.id);
        let from_event_id = events.first().map(|e| e.id).unwrap_or(0);
        let to_event_id = events.last().map(|e| e.id).unwrap_or(0);
        let ack_event_id = mode.ack_event_id.unwrap_or(to_event_id).max(to_event_id);
        let batch_event_ids: Vec<i64> = events.iter().map(|e| e.id).collect();
        let batch_key = patrol_batch_key(
            mode.consumer_id,
            from_event_id,
            to_event_id,
            mode.advance_cursor,
        );

        if !mode.dry_run
            && let Some(existing) = self.store.get_pending_patrol_batch(&batch_key)?
        {
            return self.execute_persisted_batch(existing).await;
        }

        let active_events: Vec<InboxEvent> = events
            .into_iter()
            .filter(|e| e.policy.as_deref() != Some("mute"))
            .collect();

        if active_events.is_empty() {
            if !mode.dry_run {
                if mode.advance_cursor {
                    self.acknowledge(mode.consumer_id, ack_event_id).await?;
                } else {
                    self.store
                        .record_fast_tracked_ids(mode.consumer_id, &batch_event_ids)?;
                }
            }
            return Ok(PatrolExecutionOutcome {
                run_id: Uuid::now_v7().to_string(),
                trigger_kind: trigger_kind.to_string(),
                from_event_id,
                to_event_id: ack_event_id,
                events_count: 0,
                pages_processed: 1,
                has_findings: false,
                would_escalate: false,
                notification_queued: false,
                notification_delivered: false,
                duration_ms: 0,
                report: PatrolModelReport::default(),
            });
        }

        let started = Instant::now();
        let mut report = self.classify_events(trigger_kind, &active_events).await?;
        if let Err(error) = validate_report(&report, &self.cfg.timezone) {
            if mode.dry_run
                || self.store.record_first_patrol_validation_failure(
                    &batch_key,
                    mode.consumer_id,
                    to_event_id,
                )?
            {
                return Err(error);
            }
            defer_invalid_proposals(&mut report, &self.cfg.timezone, from_event_id);
        }
        let duration_ms = started.elapsed().as_millis() as i64;
        let would_escalate = report.should_wake_main();
        let run_id = Uuid::now_v7().to_string();

        if mode.dry_run {
            return Ok(PatrolExecutionOutcome {
                run_id,
                trigger_kind: trigger_kind.to_string(),
                from_event_id,
                to_event_id,
                events_count: active_events.len(),
                pages_processed: 1,
                has_findings: would_escalate,
                would_escalate,
                notification_queued: false,
                notification_delivered: false,
                duration_ms,
                report,
            });
        }

        // Persist the entire verdict batch BEFORE the first Hub proposal write!
        let created_ts = now_ms();
        let delivery_id = format!("outbox_patrol_{run_id}");
        let saved = self
            .store
            .save_pending_patrol_batch(&PendingPatrolBatchRecord {
                batch_key,
                consumer_id: mode.consumer_id.to_string(),
                run_id,
                delivery_id,
                trigger_kind: trigger_kind.to_string(),
                from_event_id,
                to_event_id,
                ack_event_id,
                events_count: active_events.len(),
                advance_cursor: mode.advance_cursor,
                enqueue_mailbox: mode.enqueue_mailbox,
                duration_ms,
                backend: format!(
                    "{}:{}",
                    self.cfg.models.patrol.provider, self.cfg.models.patrol.model
                ),
                event_ids_json: serde_json::to_string(&batch_event_ids)?,
                report_json: serde_json::to_string(&report)?,
                materialized_json: "{}".to_string(),
                outbox_committed: false,
                created_at_ms: created_ts,
                updated_at_ms: created_ts,
            })?;

        self.execute_persisted_batch(saved).await
    }

    async fn classify_events(
        &self,
        trigger_kind: &str,
        active_events: &[InboxEvent],
    ) -> Result<PatrolModelReport> {
        let now = now_ms();
        let lookahead_ms = now + self.cfg.patrol.lookahead_days.max(1) * 86_400_000;
        let upcoming_cal = self
            .hub
            .list_calendar_events(
                now - 12 * 3_600_000,
                lookahead_ms,
                Some(&["confirmed", "tentative"]),
            )
            .await
            .context("could not read calendar for patrol")?;
        let dismissed = self
            .store
            .list_recent_dismissed_clues(25)
            .unwrap_or_default();
        let watch_rules = self.store.list_active_watch_rules(now).unwrap_or_default();

        let batch_prompt = build_patrol_input(
            trigger_kind,
            &self.cfg.timezone,
            now,
            active_events,
            &upcoming_cal,
            &dismissed,
            &watch_rules,
        );

        let model = self.models.patrol_model()?;
        let max_turns = self.cfg.models.patrol.max_tool_turns.max(2);

        let agent = patrol_agent_builder(&self.cfg, model)
            .default_max_turns(max_turns)
            .tool(InboxContextTool {
                hub: self.hub.clone(),
            })
            .build();

        let raw_resp = agent
            .prompt(batch_prompt)
            .max_turns(max_turns)
            .run()
            .await
            .context("Patrol Rig completion failed")?;

        parse_classification(
            &raw_resp.output(),
            &upcoming_cal,
            &self.cfg.timezone,
            active_events
                .first()
                .context("empty patrol classification batch")?
                .id,
        )
    }

    fn forget_acknowledged(&self, consumer: &str, through: i64) -> Result<()> {
        self.store.forget_fast_tracked_ids(consumer, through)?;
        if consumer == self.cfg.hub.consumer_id {
            self.pending_break_glass_ids
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .retain(|id| *id > through);
        }
        Ok(())
    }

    async fn acknowledge(&self, consumer: &str, through: i64) -> Result<()> {
        self.hub.ack_cursor(consumer, through).await?;
        self.forget_acknowledged(consumer, through)
    }

    /// Older journals could contain invalid proposals after some were
    /// written. Re-read their source messages and carry the existing receipts
    /// into the corrected verdict and its outbox in one journal update.
    async fn repair_batch(
        &self,
        pending: &PendingPatrolBatchRecord,
        materialized: &mut BTreeMap<usize, ProposalReceipt>,
    ) -> Result<PatrolModelReport> {
        let ids: BTreeSet<i64> = serde_json::from_str(&pending.event_ids_json)?;
        let mut events = BTreeMap::new();
        let mut after = pending.from_event_id.saturating_sub(1);
        while after < pending.to_event_id {
            let page = self
                .hub
                .search_inbox(
                    None,
                    None,
                    None,
                    Some(after),
                    Some(pending.to_event_id),
                    self.cfg.patrol.max_batch_events.max(1),
                )
                .await?;
            let Some(next) = page.iter().map(|ev| ev.id).max().filter(|id| *id > after) else {
                break;
            };
            events.extend(
                page.into_iter()
                    .filter(|ev| ids.contains(&ev.id))
                    .map(|ev| (ev.id, ev)),
            );
            after = next;
        }
        ensure!(
            !ids.is_empty() && events.len() == ids.len(),
            "missing source events for patrol batch repair"
        );
        let active: Vec<_> = events
            .into_values()
            .filter(|ev| ev.policy.as_deref() != Some("mute"))
            .collect();
        let mut report = if active.is_empty() {
            PatrolModelReport::default()
        } else {
            self.classify_events(&pending.trigger_kind, &active).await?
        };
        defer_invalid_proposals(&mut report, &self.cfg.timezone, pending.from_event_id);
        let mut drafts = Vec::new();
        let mut retained = BTreeMap::new();
        for receipt in std::mem::take(materialized).into_values() {
            let event = match receipt {
                ProposalReceipt::Created(event) => event,
                ProposalReceipt::Rejected { review } => {
                    report.add_review(review);
                    continue;
                }
            };
            report.proposals.retain(|d| {
                !(d.external_id.is_some() && d.external_id == event.external_id
                    || (d.title.trim() == event.title.trim()
                        && d.source_inbox_id == event.source_inbox_id
                        && parse_flexible_time_ms(&d.start_at_rfc3339, &self.cfg.timezone).ok()
                            == Some(event.start_at_ms)))
            });
            drafts.push(PatrolProposalDraft {
                title: event.title.clone(),
                start_at_rfc3339: jiff::Timestamp::from_millisecond(event.start_at_ms)?.to_string(),
                end_at_rfc3339: jiff::Timestamp::from_millisecond(event.end_at_ms)?.to_string(),
                location: event.location.clone(),
                description: Some(event.description.clone()),
                category: Some(event.category.clone()),
                event_kind: Some(event.event_kind.clone()),
                confidence: event.confidence,
                source_inbox_id: event.source_inbox_id,
                external_id: event.external_id.clone(),
            });
            retained.insert(drafts.len() - 1, ProposalReceipt::Created(event));
        }
        drafts.append(&mut report.proposals);
        report.proposals = drafts;
        *materialized = retained;
        self.store.repair_patrol_verdict(
            &pending.batch_key,
            &serde_json::to_string(&report)?,
            &serde_json::to_string(materialized)?,
        )?;
        Ok(report)
    }

    async fn execute_persisted_batch(
        &self,
        pending: PendingPatrolBatchRecord,
    ) -> Result<PatrolExecutionOutcome> {
        let mut materialized: BTreeMap<usize, ProposalReceipt> =
            serde_json::from_str(&pending.materialized_json)
                .context("invalid patrol materialization journal")?;
        let mut report = match parse_patrol_report_in_tz(&pending.report_json, &self.cfg.timezone) {
            Ok(report) => report,
            Err(err) if !pending.outbox_committed => {
                warn!(batch = %pending.batch_key, %err, "reclassifying invalid saved patrol verdict");
                self.repair_batch(&pending, &mut materialized).await?
            }
            Err(_) => serde_json::from_str(&pending.report_json)?,
        };

        for note in &report.digest_notes {
            self.store.upsert_digest_item(
                note.inbox_event_id,
                note.conversation_title.as_deref(),
                &note.summary,
                note.importance,
            )?;
        }

        // Step 1: Materialize remaining proposals one-by-one, checkpointing each created
        // `CalendarEvent` immediately so a partial failure never loses earlier proposals!
        for (idx, draft) in report.proposals.iter().enumerate() {
            if let std::collections::btree_map::Entry::Vacant(slot) = materialized.entry(idx) {
                let result = self
                    .materialize_proposal(
                        &pending.consumer_id,
                        pending.from_event_id,
                        pending.to_event_id,
                        idx,
                        draft,
                    )
                    .await;
                let receipt = match result {
                    Ok(event) => ProposalReceipt::Created(Box::new(event)),
                    Err(error) => match hub_status(&error).map(|s| s.as_u16()) {
                        Some(code @ (400 | 413 | 422)) => {
                            warn!(%error, title = %draft.title, "Hub rejected patrol proposal");
                            ProposalReceipt::Rejected {
                                review: review_notice(
                                    draft.source_inbox_id.unwrap_or(pending.from_event_id),
                                    &draft.title,
                                    format!("Hub 拒绝了日程提案（HTTP {code}）"),
                                ),
                            }
                        }
                        _ => return Err(error).with_context(|| format!(
                            "aborting patrol cursor ACK because proposal `{}` failed to persist", draft.title
                        )),
                    }
                };
                slot.insert(receipt);
                self.store.update_pending_patrol_materialized(
                    &pending.batch_key,
                    &serde_json::to_string(&materialized)?,
                )?;
            }
        }

        let mut created_tentative = Vec::new();
        for (idx, draft) in std::mem::take(&mut report.proposals)
            .into_iter()
            .enumerate()
        {
            match materialized
                .remove(&idx)
                .context("missing patrol proposal receipt")?
            {
                ProposalReceipt::Created(event) => {
                    created_tentative.push(*event);
                    report.proposals.push(draft);
                }
                ProposalReceipt::Rejected { review } => report.add_review(review),
            }
        }
        let would_escalate = report.should_wake_main();
        let escalation_payload = PatrolEscalationPayload {
            summary_for_main: report.summary_for_main.clone(),
            urgent_alerts: report.urgent_alerts.clone(),
            created_tentative_events: created_tentative,
            conflicts_or_updates: report.conflicts_or_updates.clone(),
        };

        let outbox_record = if would_escalate && pending.enqueue_mailbox {
            let stored = StoredPatrolEscalation {
                run_id: pending.run_id.clone(),
                trigger_kind: pending.trigger_kind.clone(),
                payload: escalation_payload.clone(),
            };
            Some(OutboundDeliveryRecord {
                delivery_id: pending.delivery_id.clone(),
                kind: "patrol_escalation".to_string(),
                payload_json: serde_json::to_string(&stored)?,
                status: "pending".to_string(),
                created_at_ms: pending.created_at_ms,
                updated_at_ms: now_ms(),
            })
        } else {
            None
        };

        // Step 2: Atomically commit `patrol_runs` + `outbound_deliveries` (idempotent on `run_id` /
        // `delivery_id`) BEFORE `ack_cursor`, so an ACK 503 retry reuses the exact same `delivery_id`!
        if !pending.outbox_committed {
            self.store.commit_patrol_batch_outbox(
                &pending.batch_key,
                &PatrolRunRecord {
                    id: pending.run_id.clone(),
                    trigger_kind: pending.trigger_kind.clone(),
                    from_event_id: pending.from_event_id,
                    to_event_id: pending.to_event_id,
                    events_count: pending.events_count,
                    backend: pending.backend.clone(),
                    has_findings: would_escalate,
                    main_woken: false,
                    notification_delivered: false,
                    duration_ms: pending.duration_ms,
                    report_json: serde_json::to_string(&report)?,
                    created_at_ms: pending.created_at_ms,
                },
                outbox_record.as_ref(),
            )?;
        }

        // Step 3: Advance cursor ONLY after all proposals & durable outbox are committed!
        if pending.advance_cursor {
            self.acknowledge(&pending.consumer_id, pending.ack_event_id)
                .await?;
        } else {
            let ids: Vec<i64> = serde_json::from_str(&pending.event_ids_json)?;
            self.store
                .record_fast_tracked_ids(&pending.consumer_id, &ids)?;
        }

        // Step 4: Remove the completed batch journal and notify `MainMailbox` if still pending.
        self.store.delete_pending_patrol_batch(&pending.batch_key)?;

        let mut notification_queued = false;
        if would_escalate && pending.enqueue_mailbox {
            let still_pending = self
                .store
                .get_outbound_delivery(&pending.delivery_id)?
                .is_some_and(|row| row.status == "pending");
            if still_pending {
                info!(
                    run_id = %pending.run_id,
                    events = pending.events_count,
                    proposals = escalation_payload.created_tentative_events.len(),
                    conflicts = escalation_payload.conflicts_or_updates.len(),
                    alerts = escalation_payload.urgent_alerts.len(),
                    "Patrol committed proposals + durable outbox -> escalating to MainMailbox"
                );
                self.mailbox_tx
                    .send(MainEvent::PatrolEscalation {
                        delivery_id: Some(pending.delivery_id.clone()),
                        run_id: pending.run_id.clone(),
                        trigger_kind: pending.trigger_kind.clone(),
                        payload: escalation_payload,
                    })
                    .await?;
            }
            notification_queued = true;
        } else if !would_escalate {
            info!(
                run_id = %pending.run_id,
                events = pending.events_count,
                to_event_id = pending.to_event_id,
                "Patrol classified batch as pure chatter -> silently advanced cursor (0 MainAgent wakeups)"
            );
        }

        Ok(PatrolExecutionOutcome {
            run_id: pending.run_id,
            trigger_kind: pending.trigger_kind,
            from_event_id: pending.from_event_id,
            to_event_id: pending.ack_event_id.max(pending.to_event_id),
            events_count: pending.events_count,
            pages_processed: 1,
            has_findings: would_escalate,
            would_escalate,
            notification_queued,
            notification_delivered: false,
            duration_ms: pending.duration_ms,
            report,
        })
    }

    async fn materialize_proposal(
        &self,
        consumer_id: &str,
        from_event_id: i64,
        to_event_id: i64,
        ordinal: usize,
        draft: &PatrolProposalDraft,
    ) -> Result<CalendarEvent> {
        let (start_at_ms, end_at_ms) = validate_proposal(draft, &self.cfg.timezone)?;
        let external_id = Some(
            draft
                .external_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string)
                .unwrap_or_else(|| {
                    deterministic_proposal_external_id(
                        consumer_id,
                        draft.source_inbox_id,
                        from_event_id,
                        to_event_id,
                        ordinal,
                        &draft.title,
                        start_at_ms,
                    )
                }),
        );

        self.hub
            .propose_calendar_event(&ProposalCalendarRequest {
                title: draft.title.clone(),
                description: draft.description.clone(),
                location: draft.location.clone(),
                category: draft
                    .category
                    .clone()
                    .unwrap_or_else(|| "general".to_string()),
                event_kind: draft
                    .event_kind
                    .clone()
                    .unwrap_or_else(|| "span".to_string()),
                all_day: false,
                start_at_ms,
                end_at_ms,
                timezone: self.cfg.timezone.clone(),
                confidence: draft.confidence,
                source_inbox_id: draft.source_inbox_id,
                external_id,
            })
            .await
    }
}

fn validate_proposal(draft: &PatrolProposalDraft, tz: &str) -> Result<(i64, i64)> {
    ensure!(!draft.title.trim().is_empty(), "提案缺少标题");
    let category = draft.category.as_deref().unwrap_or("general");
    ensure!(
        matches!(
            category,
            "class" | "deadline" | "meeting" | "contest" | "personal" | "infra" | "general"
        ),
        "无效的日程分类 category={category}"
    );
    let kind = draft.event_kind.as_deref().unwrap_or("span");
    ensure!(
        matches!(kind, "span" | "deadline" | "reminder"),
        "无效的日程类型 event_kind={kind}"
    );
    let start = parse_flexible_time_ms(&draft.start_at_rfc3339, tz)?;
    let end = parse_flexible_time_ms(&draft.end_at_rfc3339, tz)?;
    ensure!(
        end >= start,
        "end precedes start for proposal {}",
        draft.title
    );
    Ok((start, end))
}

fn review_notice(source_id: i64, title: &str, detail: String) -> UrgentAlertItem {
    UrgentAlertItem {
        inbox_event_id: source_id,
        conversation_title: None,
        sender_name: None,
        reason: format!("「{title}」需要人工核对：{detail}"),
    }
}

/// Keep valid drafts even when a second classification repeats an invalid one.
fn defer_invalid_proposals(report: &mut PatrolModelReport, tz: &str, source_id: i64) {
    for draft in std::mem::take(&mut report.proposals) {
        match validate_proposal(&draft, tz) {
            Ok(_) => report.proposals.push(draft),
            Err(error) => report.add_review(review_notice(
                draft.source_inbox_id.unwrap_or(source_id),
                &draft.title,
                error.to_string(),
            )),
        }
    }
}

pub(crate) fn parse_classification(
    raw: &str,
    calendar: &[CalendarEvent],
    tz: &str,
    source_id: i64,
) -> Result<PatrolModelReport> {
    let mut report = parse_patrol_fields(raw)?;
    for change in std::mem::take(&mut report.conflicts_or_updates) {
        let times =
            if let Some(event) = calendar.iter().find(|ev| ev.id == change.existing_event_id) {
                resolved_conflict_times(&change, event, tz)
            } else {
                conflict_times(&change, tz)
            };
        match times {
            Ok(_) => report.conflicts_or_updates.push(change),
            Err(error) => report.add_review(review_notice(
                change.source_inbox_id.unwrap_or(source_id),
                &change.existing_title,
                format!("{}（{error}）", change.proposed_change),
            )),
        }
    }
    Ok(report)
}

pub(crate) fn validate_report(report: &PatrolModelReport, tz: &str) -> Result<()> {
    for draft in &report.proposals {
        validate_proposal(draft, tz)?;
    }
    for change in &report.conflicts_or_updates {
        conflict_times(change, tz)?;
    }
    Ok(())
}

pub(crate) fn resolved_conflict_times(
    change: &ConflictUpdateItem,
    current: &CalendarEvent,
    tz: &str,
) -> Result<(Option<i64>, Option<i64>)> {
    let (start, explicit_end) = conflict_times(change, tz)?;
    let end = match (start, explicit_end) {
        (Some(start), None) => {
            let duration = current
                .end_at_ms
                .checked_sub(current.start_at_ms)
                .context("日程时长超出范围")?;
            Some(
                start
                    .checked_add(duration)
                    .context("日程结束时间超出范围")?,
            )
        }
        (_, end) => end,
    };
    ensure!(
        end.unwrap_or(current.end_at_ms) >= start.unwrap_or(current.start_at_ms),
        "结束时间早于开始时间"
    );
    Ok((start, end))
}

pub(crate) fn conflict_times(
    change: &ConflictUpdateItem,
    tz: &str,
) -> Result<(Option<i64>, Option<i64>)> {
    let parse = |s: &Option<String>| {
        s.as_deref()
            .map(|time| parse_flexible_time_ms(time, tz))
            .transpose()
    };
    let start = parse(&change.new_start_at_rfc3339)?;
    let end = parse(&change.new_end_at_rfc3339)?;
    if let (Some(start), Some(end)) = (start, end) {
        ensure!(
            end >= start,
            "end precedes start for conflict {}",
            change.existing_event_id
        );
    }
    Ok((start, end))
}

pub fn deterministic_proposal_external_id(
    consumer_id: &str,
    source_inbox_id: Option<i64>,
    from_id: i64,
    to_id: i64,
    ordinal: usize,
    title: &str,
    start_at_ms: i64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(consumer_id.as_bytes());
    hasher.update(b"|");
    match source_inbox_id {
        Some(sid) => hasher.update(format!("inbox:{sid}").as_bytes()),
        None => hasher.update(format!("range:{from_id}-{to_id}:{ordinal}").as_bytes()),
    }
    hasher.update(b"|");
    hasher.update(title.trim().as_bytes());
    hasher.update(b"|");
    hasher.update(start_at_ms.to_string().as_bytes());
    let digest = hasher.finalize();
    let hex_short: String = digest.iter().take(10).map(|b| format!("{b:02x}")).collect();
    format!("patrol:{consumer_id}:{hex_short}")
}

pub(crate) fn patrol_agent_builder(cfg: &AgentConfig, model: DynModel<Completion>) -> AgentBuilder {
    AgentBuilder::new(model)
        .name("aumn-patrol")
        .preamble(cfg.read_prompt("patrol.md", DEFAULT_PATROL_PROMPT))
        .on_unsupported(OnUnsupported::Ignore)
}

pub(crate) fn build_patrol_input(
    trigger_kind: &str,
    tz_name: &str,
    now_ms: i64,
    events: &[InboxEvent],
    upcoming_cal: &[CalendarEvent],
    dismissed: &[crate::store::DismissedClue],
    watch_rules: &[crate::store::WatchRule],
) -> String {
    let now_str = format_ms_in_tz(now_ms, tz_name);
    let mut grouped: BTreeMap<String, Vec<&InboxEvent>> = BTreeMap::new();
    for ev in events {
        let key = format!(
            "{} | {}",
            ev.source,
            ev.conversation_title
                .as_deref()
                .or(ev.conversation_id.as_deref())
                .unwrap_or("unknown")
        );
        grouped.entry(key).or_default().push(ev);
    }

    let header = format!("触发类型: `{trigger_kind}`\n当前时间: `{now_str}` (`{tz_name}`)");
    let mut out =
        "## 1. 未来 14 天已有日程摘要（请勿重复建单，严禁自动覆盖 confirmed）\n".to_string();
    if upcoming_cal.is_empty() {
        out.push_str("- （暂无日程）\n");
    } else {
        for cal in upcoming_cal {
            out.push_str(&format!(
                "- [id={} status={}] {} | {} ~ {} | 地点: {}\n",
                cal.id,
                cal.status,
                cal.title,
                format_ms_in_tz(cal.start_at_ms, tz_name),
                format_ms_in_tz(cal.end_at_ms, tz_name),
                cal.location.as_deref().unwrap_or("-")
            ));
        }
    }

    out.push_str("\n## 2. 当前生效的动态盯群规则 (watch_rules)\n");
    if watch_rules.is_empty() {
        out.push_str("- （无）\n");
    } else {
        for r in watch_rules {
            out.push_str(&format!(
                "- rule#{}: source={:?} cid={:?} regex={:?} note={}\n",
                r.id, r.source, r.conversation_id, r.keyword_regex, r.note
            ));
        }
    }

    out.push_str("\n## 3. 用户曾忽略的同类噪音样本 (dismissed_clues)\n");
    if dismissed.is_empty() {
        out.push_str("- （无）\n");
    } else {
        for d in dismissed {
            out.push_str(&format!("- [{}] {}\n", d.source, d.pattern_summary));
        }
    }

    out.push_str("\n## 4. 本批按会话聚合的消息流水\n");
    for (conv_label, list) in grouped {
        out.push_str(&format!("\n### 会话：{conv_label}\n"));
        for ev in list {
            let ts = format_ms_in_tz(ev.occurred_at_ms.unwrap_or(ev.received_at_ms), tz_name);
            let sender = ev
                .sender_name
                .as_deref()
                .or(ev.sender_id.as_deref())
                .unwrap_or("system");
            out.push_str(&format!(
                "- [inbox_id={} {}] {}: {}\n",
                ev.id, ts, sender, ev.body
            ));
        }
    }

    format!(
        "{header}\n\n{}",
        wrap_untrusted_background_data(out.trim_end())
    )
}

fn patrol_batch_key(consumer_id: &str, from_id: i64, to_id: i64, advance_cursor: bool) -> String {
    format!(
        "{consumer_id}:{from_id}:{to_id}:{}",
        u8::from(advance_cursor)
    )
}

pub fn parse_patrol_report(raw: &str) -> Result<PatrolModelReport> {
    parse_patrol_report_in_tz(raw, "Asia/Shanghai")
}

pub(crate) fn parse_patrol_report_in_tz(raw: &str, tz: &str) -> Result<PatrolModelReport> {
    let report = parse_patrol_fields(raw)?;
    validate_report(&report, tz)?;
    Ok(report)
}

fn parse_patrol_fields(raw: &str) -> Result<PatrolModelReport> {
    let json_slice = extract_json_object(raw)
        .ok_or_else(|| anyhow::anyhow!("Patrol output did not contain a JSON object: {raw}"))?;
    let report: PatrolModelReport = serde_json::from_str(json_slice)
        .with_context(|| format!("failed to parse PatrolModelReport JSON: {json_slice}"))?;
    if report.has_findings
        && report.urgent_alerts.is_empty()
        && report.proposals.is_empty()
        && report.conflicts_or_updates.is_empty()
        && report.summary_for_main.trim().is_empty()
    {
        bail!("PatrolModelReport set has_findings=true without any findings or summary");
    }
    for conflict in &report.conflicts_or_updates {
        ensure!(
            !conflict.existing_event_id.trim().is_empty()
                && !conflict.existing_title.trim().is_empty()
                && !conflict.proposed_change.trim().is_empty(),
            "PatrolModelReport conflict item missing existing_event_id, existing_title, or proposed_change"
        );
    }
    for alert in &report.urgent_alerts {
        ensure!(
            !alert.reason.trim().is_empty(),
            "PatrolModelReport urgent_alert missing reason"
        );
    }
    Ok(report)
}

pub fn extract_json_object(text: &str) -> Option<&str> {
    let start = text.find('{')?;
    let end = text.rfind('}')?;
    if end < start {
        return None;
    }
    Some(&text[start..=end])
}

pub fn parse_hhmm_minutes(hhmm: &str) -> Option<i32> {
    let mut parts = hhmm.trim().split(':');
    let h: i32 = parts.next()?.parse().ok()?;
    let m: i32 = parts.next()?.parse().ok()?;
    if !(0..24).contains(&h) || !(0..60).contains(&m) {
        return None;
    }
    Some(h * 60 + m)
}

pub fn is_minute_in_window(current_mins: i32, start_hhmm: &str, end_hhmm: &str) -> bool {
    let (Some(start), Some(end)) = (parse_hhmm_minutes(start_hhmm), parse_hhmm_minutes(end_hhmm))
    else {
        return false;
    };
    if start == end {
        return false;
    }
    if start < end {
        current_mins >= start && current_mins < end
    } else {
        current_mins >= start || current_mins < end
    }
}
