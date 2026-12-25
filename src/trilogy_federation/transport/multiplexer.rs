//! Multiplexed SSE & Adaptive Change-Feed Consumer (`TrilogyStreamMultiplexer`)
//! uniting `aumn-cal` (`/v1/sync/stream` + `/v1/sync` + `/v1/reminders/due`) and `aumn-hub` (`/v1/inbox`).

use std::collections::BTreeSet;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::cursor_store::{STREAM_CAL_REMINDERS, STREAM_CAL_SYNC, STREAM_HUB_INBOX};
use super::dual_client::TrilogyDualClient;
use super::protocol::{CalSyncDelta, UnifiedTrilogyEvent};
use super::sse_codec::{SseFrameDecoder, SseReconnectController, SseStreamItem};
use super::trace::{CausalTraceContext, TrilogyEntityUri, TrilogyServiceId};
use crate::inbox_client::InboxEvent;
use crate::store::now_ms;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MultiplexerConfig {
    pub hub_page_limit: usize,
    pub hub_active_poll_ms: u64,
    pub hub_idle_poll_ms: u64,
    pub cal_fallback_poll_ms: u64,
    pub cal_reminder_poll_ms: u64,
    pub reminder_lookahead_mins: u32,
    pub outbox_flush_interval_ms: u64,
    pub vip_senders: BTreeSet<String>,
    pub urgent_keywords: Vec<String>,
    pub auto_ack_hub_cursor: bool,
}

impl Default for MultiplexerConfig {
    fn default() -> Self {
        Self {
            hub_page_limit: 50,
            hub_active_poll_ms: 250,
            hub_idle_poll_ms: 2_000,
            cal_fallback_poll_ms: 5_000,
            cal_reminder_poll_ms: 30_000,
            reminder_lookahead_mins: 35,
            outbox_flush_interval_ms: 5_000,
            vip_senders: BTreeSet::new(),
            urgent_keywords: [
                "urgent", "asap", "emergency", "reschedule", "running late", "紧急", "马上", "改期", "临时取消",
            ]
            .into_iter()
            .map(str::to_owned)
            .collect(),
            auto_ack_hub_cursor: false,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MultiplexerCycleStats {
    pub hub_break_glass_emitted: usize,
    pub hub_routine_events_emitted: usize,
    pub cal_entities_emitted: usize,
    pub cal_echoes_suppressed: usize,
    pub cal_reminders_emitted: usize,
    pub outbox_delivered: usize,
}

#[derive(Clone)]
pub struct TrilogyStreamMultiplexer {
    client: TrilogyDualClient,
    cfg: MultiplexerConfig,
}

impl TrilogyStreamMultiplexer {
    pub fn new(client: TrilogyDualClient, cfg: MultiplexerConfig) -> Self {
        Self { client, cfg }
    }

    pub fn client(&self) -> &TrilogyDualClient { &self.client }
    pub fn config(&self) -> &MultiplexerConfig { &self.cfg }

    pub async fn bootstrap(&self) -> Result<()> {
        let now = now_ms();
        let cid = &self.client.config().hub_consumer_id;
        self.client.cursors().ensure_stream(STREAM_HUB_INBOX, TrilogyServiceId::AumnHub, cid, 0, now)?;
        self.client.cursors().ensure_stream(STREAM_CAL_SYNC, TrilogyServiceId::AumnCal, cid, 0, now)?;
        self.client.cursors().ensure_stream(STREAM_CAL_REMINDERS, TrilogyServiceId::AumnCal, cid, 0, now)?;

        let boot_trace = self.client.new_trace("multiplexer_bootstrap", None);
        if self.client.config().hub.enabled {
            let _ = self.client.negotiate_peer(TrilogyServiceId::AumnHub, &boot_trace).await;
            if let Ok(remote_cur) = self.client.get_hub_cursor(cid, &boot_trace).await {
                let _ = self.client.cursors().reconcile_with_remote_hub_cursor(
                    STREAM_HUB_INBOX,
                    remote_cur.last_event_id,
                    remote_cur.latest_inbox_id,
                    Some(&boot_trace.trace_id),
                    now_ms(),
                );
            }
        }
        if self.client.config().cal.enabled {
            let _ = self.client.negotiate_peer(TrilogyServiceId::AumnCal, &boot_trace).await;
        }
        Ok(())
    }

    pub async fn poll_once(&self, out_tx: &mpsc::Sender<UnifiedTrilogyEvent>) -> Result<MultiplexerCycleStats> {
        let mut stats = MultiplexerCycleStats::default();
        if let Ok(drain) = self.client.flush_outbox_once("multiplexer", 25).await {
            stats.outbox_delivered = drain.delivered;
        }
        if self.client.config().hub.enabled && self.client.circuits().is_peer_healthy(TrilogyServiceId::AumnHub, now_ms()) {
            self.ingest_hub_step(out_tx, &mut stats).await?;
        }
        if self.client.config().cal.enabled && self.client.circuits().is_peer_healthy(TrilogyServiceId::AumnCal, now_ms()) {
            self.hydrate_cal_delta_step(out_tx, &mut stats).await?;
            self.poll_cal_reminders_step(out_tx, &mut stats).await?;
        }
        Ok(stats)
    }

    pub async fn run_until_cancelled(
        self,
        out_tx: mpsc::Sender<UnifiedTrilogyEvent>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        self.bootstrap().await?;
        let (sse_tx, mut sse_rx) = mpsc::channel::<SseStreamItem>(128);

        if self.client.config().cal.enabled && self.client.config().cal.has_http() {
            let sse_client = self.client.clone();
            let sse_out = out_tx.clone();
            let sse_sd = shutdown.clone();
            let init_cur = self
                .client
                .cursors()
                .get_cursor(STREAM_CAL_SYNC)?
                .map(|c| c.committed_cursor.to_string())
                .filter(|s| s != "0");

            tokio::spawn(async move {
                let mut decoder = SseFrameDecoder::default().with_initial_last_event_id(init_cur);
                let mut reconnect = SseReconnectController::new(1_000, 30_000, 45_000, 0xA04E_CA11);
                while !sse_sd.is_cancelled() {
                    let cur_q = decoder.last_event_id().and_then(|s| s.parse::<i64>().ok()).unwrap_or(0);
                    let path = format!("/v1/sync/stream?updated_since_ms={cur_q}");
                    let res = tokio::select! {
                        biased;
                        _ = sse_sd.cancelled() => break,
                        r = sse_client.pump_sse_once(TrilogyServiceId::AumnCal, &path, &mut decoder, &mut reconnect, &sse_tx) => r,
                    };
                    if let Err(err) = res {
                        let _ = sse_out
                            .send(UnifiedTrilogyEvent::PeerHealthTransition {
                                peer: TrilogyServiceId::AumnCal,
                                reachable: false,
                                transport_lane: "sse".to_owned(),
                                detail: format!("{err:#}"),
                                at_ms: now_ms(),
                            })
                            .await;
                        let delay = reconnect.next_backoff(decoder.server_retry_ms());
                        tokio::select! {
                            _ = sse_sd.cancelled() => break,
                            _ = tokio::time::sleep(delay) => {}
                        }
                    }
                }
            });
        }

        let mut hub_timer = tokio::time::interval(Duration::from_millis(self.cfg.hub_idle_poll_ms.max(100)));
        let mut cal_timer = tokio::time::interval(Duration::from_millis(self.cfg.cal_fallback_poll_ms.max(500)));
        let mut rem_timer = tokio::time::interval(Duration::from_millis(self.cfg.cal_reminder_poll_ms.max(1_000)));
        let mut obx_timer = tokio::time::interval(Duration::from_millis(self.cfg.outbox_flush_interval_ms.max(500)));
        for t in [&mut hub_timer, &mut cal_timer, &mut rem_timer, &mut obx_timer] {
            t.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        }

        loop {
            let mut stats = MultiplexerCycleStats::default();
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                Some(item) = sse_rx.recv() => {
                    if let SseStreamItem::Event(f) = item && (f.event_type == "change" || f.event_type == "message") {
                        let _ = self.hydrate_cal_delta_step(&out_tx, &mut stats).await;
                    }
                }
                _ = hub_timer.tick() => if self.client.config().hub.enabled { let _ = self.ingest_hub_step(&out_tx, &mut stats).await; },
                _ = cal_timer.tick() => if self.client.config().cal.enabled { let _ = self.hydrate_cal_delta_step(&out_tx, &mut stats).await; },
                _ = rem_timer.tick() => if self.client.config().cal.enabled { let _ = self.poll_cal_reminders_step(&out_tx, &mut stats).await; },
                _ = obx_timer.tick() => { let _ = self.client.flush_outbox_once("multiplexer", 25).await; }
            }
        }
        Ok(())
    }

    async fn ingest_hub_step(&self, out_tx: &mpsc::Sender<UnifiedTrilogyEvent>, stats: &mut MultiplexerCycleStats) -> Result<()> {
        let cur_row = self.client.cursors().ensure_stream(
            STREAM_HUB_INBOX,
            TrilogyServiceId::AumnHub,
            &self.client.config().hub_consumer_id,
            0,
            now_ms(),
        )?;
        let fetch_trace = self.client.new_trace("hub_inbox_poll", None);
        let page = self
            .client
            .fetch_hub_page(Some(cur_row.committed_cursor), None, None, None, None, Some("mute"), self.cfg.hub_page_limit, &fetch_trace)
            .await?;
        if page.events.is_empty() {
            return Ok(());
        }

        let mut sorted = page.events;
        sorted.sort_by_key(|e| e.id);
        let max_id = sorted.last().map(|e| e.id).unwrap_or(cur_row.committed_cursor).max(page.next_cursor);
        let ids: Vec<i64> = sorted.iter().map(|e| e.id).collect();
        self.client.cursors().register_in_flight_batch(STREAM_HUB_INBOX, &ids)?;

        let now = now_ms();
        let mut routine_batch = Vec::new();
        for ev in sorted {
            let is_echo = ev.sender_id.as_deref() == Some("aumn-agent-trilogy")
                || (ev.conversation_id.as_deref().zip(ev.external_id.as_deref()).is_some_and(|(cid, ext)| {
                    self.client.lineage().is_self_echo(&TrilogyEntityUri::hub_conversation(&ev.source, cid), ext, now)
                }));
            if is_echo {
                let _ = self.client.cursors().complete_event_in_window(STREAM_HUB_INBOX, ev.id, None, now);
                continue;
            }
            if self.is_break_glass_event(&ev) {
                let trace = CausalTraceContext::deterministic_root(
                    TrilogyServiceId::AumnHub,
                    "break_glass_ingest",
                    &format!("hub:{}", ev.id),
                    self.client.hlc().tick(now_ms()),
                    Some(TrilogyEntityUri::hub_message(ev.id)),
                );
                let id = ev.id;
                if out_tx.send(UnifiedTrilogyEvent::HubBreakGlassMessage { event: Box::new(ev), trace }).await.is_ok() {
                    stats.hub_break_glass_emitted += 1;
                    let _ = self.client.cursors().complete_event_in_window(STREAM_HUB_INBOX, id, None, now_ms());
                }
            } else {
                routine_batch.push(ev);
            }
        }

        if !routine_batch.is_empty() {
            let first_id = routine_batch[0].id;
            let batch_ids: Vec<i64> = routine_batch.iter().map(|e| e.id).collect();
            let count = routine_batch.len();
            let trace = CausalTraceContext::deterministic_root(
                TrilogyServiceId::AumnHub,
                "hub_batch_ingest",
                &format!("hub:{first_id}..{max_id}"),
                self.client.hlc().tick(now_ms()),
                Some(TrilogyEntityUri::hub_message(first_id)),
            );
            if out_tx
                .send(UnifiedTrilogyEvent::HubMessageBatch { events: routine_batch, cursor_through: max_id, has_more: page.has_more, trace })
                .await
                .is_ok()
            {
                stats.hub_routine_events_emitted += count;
                for id in batch_ids {
                    let _ = self.client.cursors().complete_event_in_window(STREAM_HUB_INBOX, id, None, now_ms());
                }
            }
        }

        if self.cfg.auto_ack_hub_cursor
            && let Some(updated_cur) = self.client.cursors().get_cursor(STREAM_HUB_INBOX)?
            && updated_cur.pending_remote_ack_lag() > 0
        {
            let _ = self
                .client
                .ack_hub_cursor_resilient(&self.client.config().hub_consumer_id, updated_cur.committed_cursor, None, None, &fetch_trace)
                .await;
        }
        Ok(())
    }

    async fn hydrate_cal_delta_step(&self, out_tx: &mpsc::Sender<UnifiedTrilogyEvent>, stats: &mut MultiplexerCycleStats) -> Result<()> {
        let cur = self.client.cursors().ensure_stream(
            STREAM_CAL_SYNC,
            TrilogyServiceId::AumnCal,
            &self.client.config().hub_consumer_id,
            0,
            now_ms(),
        )?;
        let prev_cursor = cur.committed_cursor;
        let trace = self.client.new_trace("cal_sync_hydrate", None);
        let mut delta = self.client.fetch_cal_sync_delta(prev_cursor, &trace).await?;

        let now = now_ms();
        let before_count = delta.total_changed_entities();
        self.filter_self_echoes_from_cal_delta(&mut delta, now);
        let after_count = delta.total_changed_entities();
        let suppressed = before_count.saturating_sub(after_count);
        stats.cal_echoes_suppressed += suppressed;

        if delta.cursor_ms > prev_cursor {
            self.client.cursors().advance_monotonic(
                STREAM_CAL_SYNC,
                delta.cursor_ms,
                Some(&delta.cursor_ms.to_string()),
                after_count as u64,
                None,
                now,
            )?;
        }
        if !delta.is_empty() {
            stats.cal_entities_emitted += after_count;
            let emit_trace = CausalTraceContext::deterministic_root(
                TrilogyServiceId::AumnCal,
                "cal_delta_emit",
                &format!("cal:{}..{}", prev_cursor, delta.cursor_ms),
                self.client.hlc().tick(now),
                delta.events.first().map(|e| TrilogyEntityUri::cal_event(&e.id)),
            );
            let _ = out_tx
                .send(UnifiedTrilogyEvent::CalEntityDelta {
                    delta: Box::new(delta),
                    previous_cursor_ms: prev_cursor,
                    echo_filtered_count: suppressed,
                    trace: emit_trace,
                })
                .await;
        }
        Ok(())
    }

    async fn poll_cal_reminders_step(&self, out_tx: &mpsc::Sender<UnifiedTrilogyEvent>, stats: &mut MultiplexerCycleStats) -> Result<()> {
        let cur = self.client.cursors().ensure_stream(
            STREAM_CAL_REMINDERS,
            TrilogyServiceId::AumnCal,
            &self.client.config().hub_consumer_id,
            0,
            now_ms(),
        )?;
        let trace = self.client.new_trace("cal_due_reminders", None);
        let mut reminders = self.client.fetch_cal_due_reminders(self.cfg.reminder_lookahead_mins, &trace).await?;
        reminders.retain(|r| r.trigger_at_ms > cur.committed_cursor);
        if reminders.is_empty() {
            return Ok(());
        }
        let max_trig = reminders.iter().map(|r| r.trigger_at_ms).max().unwrap_or(cur.committed_cursor);
        let count = reminders.len();
        if out_tx
            .send(UnifiedTrilogyEvent::CalDueReminders { reminders, trace: self.client.child_trace(&trace, "emit_reminders")? })
            .await
            .is_ok()
        {
            stats.cal_reminders_emitted += count;
            self.client.cursors().advance_monotonic(STREAM_CAL_REMINDERS, max_trig, None, count as u64, None, now_ms())?;
        }
        Ok(())
    }

    fn filter_self_echoes_from_cal_delta(&self, delta: &mut CalSyncDelta, now_ms: i64) {
        let lin = self.client.lineage();
        delta.events.retain(|ev| !lin.is_self_echo(&TrilogyEntityUri::cal_event(&ev.id), &format!("v{}", ev.version), now_ms));
        delta.todos.retain(|td| !lin.is_self_echo(&TrilogyEntityUri::cal_todo(&td.id), &format!("v{}", td.version), now_ms));
        delta.tracked_items.retain(|ti| !lin.is_self_echo(&TrilogyEntityUri::agent_tracking(&ti.id), "synced", now_ms));
    }

    pub fn is_break_glass_event(&self, ev: &InboxEvent) -> bool {
        if ev.policy.as_deref() == Some("priority") || ev.meta_json.get("urgent").and_then(Value::as_bool).unwrap_or(false) {
            return true;
        }
        if ev.sender_id.as_deref().is_some_and(|s| self.cfg.vip_senders.iter().any(|v| v.eq_ignore_ascii_case(s)))
            || ev.sender_name.as_deref().is_some_and(|s| self.cfg.vip_senders.iter().any(|v| v.eq_ignore_ascii_case(s)))
        {
            return true;
        }
        let body_l = ev.body.to_lowercase();
        let title_l = ev.title.as_deref().unwrap_or_default().to_lowercase();
        self.cfg.urgent_keywords.iter().any(|kw| {
            let n = kw.to_lowercase();
            !n.is_empty() && (body_l.contains(&n) || title_l.contains(&n))
        })
    }
}
