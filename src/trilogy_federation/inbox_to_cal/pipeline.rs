//! End-to-End Hub-to-Cal Autonomous Intent & Schedule Compiler Pipeline (`HubToCalCompiler`).
//!
//! Connects `aumn-hub` inbound streams (`InboxEvent` / `UnifiedTrilogyEvent`) to `aumn-cal`
//! tentative event proposals, in-place draft patches, cancellations, deadline todos, waiting-on
//! trackers, conflict checks, and proactive `AgentWakeupEnvelope` conflict escalations.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::compiler_store::CompilerLedgerStore;
use super::conflict_analyzer::{
    ConflictAnalyzerConfig, ConflictSeverity, ScheduleConflictAnalyzer, ScheduleConflictReport,
};
use super::dedup_correlator::{
    ClusterLifecycleState, CorrelationDecision, DedupCorrelatorConfig, DraftProposalCluster,
    ProposalDraftCorrelator, compute_bilingual_simhash,
};
use super::intent_extractor::{CompiledIntentKind, ExtractedHubIntent, HubIntentExtractor};
use super::temporal_parser::BilingualTemporalParser;
use super::thread_digest::ThreadContextSynthesizer;
use super::todo_tracker_compiler::{
    CompiledTodoProposal, TodoTrackerCompiler, TodoTrackerCompilerConfig, WaitingOnTrackerDraft,
};
use crate::cal_client::{CalGoal, CalendarEvent, PatchCalendarRequest, ProposalCalendarRequest};
use crate::inbox_client::InboxEvent;
use crate::store::now_ms;
use crate::trilogy_federation::transport::{
    AgentWakeupEnvelope, CalWorkdayEntry, CausalTraceContext, ResilientWriteOutcome,
    TrilogyDualClient, WakeupSeverity, WakeupTriggerKind,
};

const DAY_MS: i64 = 86_400_000;

/// Unified configuration for [`HubToCalCompiler`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubToCalCompilerConfig {
    pub timezone: String,
    pub self_aliases: Vec<String>,
    /// Minimum confidence (`0.0..=1.0`) required to materialize a proposal into `aumn-cal`.
    pub min_proposal_confidence: f64,
    /// Calendar horizon lookahead days fetched before conflict checking (default: `21`).
    pub conflict_lookahead_days: i64,
    /// When `true`, compute intents, correlations, and conflict reports without mutating `aumn-cal`.
    pub dry_run: bool,
    pub correlator: DedupCorrelatorConfig,
    pub conflict: ConflictAnalyzerConfig,
    pub todo_tracker: TodoTrackerCompilerConfig,
}

impl Default for HubToCalCompilerConfig {
    fn default() -> Self {
        Self {
            timezone: "Asia/Shanghai".to_owned(),
            self_aliases: Vec::new(),
            min_proposal_confidence: 0.72,
            conflict_lookahead_days: 21,
            dry_run: false,
            correlator: DedupCorrelatorConfig::default(),
            conflict: ConflictAnalyzerConfig::default(),
            todo_tracker: TodoTrackerCompilerConfig::default(),
        }
    }
}

/// Per-message compilation action & materialization receipt.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum MessageCompilationAction {
    AlreadyProcessed {
        hub_event_id: i64,
    },
    IgnoredNoise {
        hub_event_id: i64,
        reason: String,
    },
    EventProposed {
        hub_event_id: i64,
        cluster_id: String,
        cal_event_id: Option<String>,
        queued_offline: bool,
        conflict: ScheduleConflictReport,
        proposal_markdown: String,
    },
    EventPatched {
        hub_event_id: i64,
        cluster_id: String,
        cal_event_id: Option<String>,
        matched_reason: String,
        time_shifted: bool,
        location_enriched: bool,
        queued_offline: bool,
        conflict: ScheduleConflictReport,
    },
    EventCancelled {
        hub_event_id: i64,
        cluster_id: String,
        cal_event_id: Option<String>,
        queued_offline: bool,
    },
    TodoProposed {
        hub_event_id: i64,
        cluster_id: String,
        todo: CompiledTodoProposal,
        cal_todo_id: Option<String>,
        queued_offline: bool,
    },
    WaitingTrackerRegistered {
        hub_event_id: i64,
        tracker: WaitingOnTrackerDraft,
        synced_to_cal: bool,
    },
}

/// Aggregated report produced by [`HubToCalCompiler::compile_batch`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompilationBatchReport {
    pub evaluated_count: usize,
    pub events_proposed: usize,
    pub events_patched_deduped: usize,
    pub events_cancelled: usize,
    pub todos_proposed: usize,
    pub waiting_trackers_created: usize,
    pub conflicts_detected: usize,
    pub ignored_or_duplicate: usize,
    pub actions: Vec<MessageCompilationAction>,
    pub generated_wakeups: Vec<AgentWakeupEnvelope>,
}

/// Cached `aumn-cal` context snapshot fetched once per compilation batch.
struct CalHorizonSnapshot {
    events: Vec<CalendarEvent>,
    workdays: Vec<CalWorkdayEntry>,
    goals: Vec<CalGoal>,
}

/// Autonomous Hub-to-Cal Schedule & Commitment Compiler.
#[derive(Clone)]
pub struct HubToCalCompiler {
    cfg: HubToCalCompilerConfig,
    client: TrilogyDualClient,
    store: CompilerLedgerStore,
    extractor: HubIntentExtractor,
    correlator: ProposalDraftCorrelator,
    conflict_analyzer: ScheduleConflictAnalyzer,
    thread_synth: ThreadContextSynthesizer,
    todo_compiler: TodoTrackerCompiler,
}

impl HubToCalCompiler {
    pub fn new(
        cfg: HubToCalCompilerConfig,
        client: TrilogyDualClient,
        store: CompilerLedgerStore,
    ) -> Self {
        let parser = BilingualTemporalParser::new(cfg.timezone.clone());
        let extractor = HubIntentExtractor::new(parser).with_self_aliases(cfg.self_aliases.clone());
        let correlator = ProposalDraftCorrelator::new(cfg.correlator.clone());
        let conflict_analyzer = ScheduleConflictAnalyzer::new(cfg.conflict.clone());
        let thread_synth = ThreadContextSynthesizer::new(160);
        let todo_compiler = TodoTrackerCompiler::new(cfg.todo_tracker.clone());

        Self {
            cfg,
            client,
            store,
            extractor,
            correlator,
            conflict_analyzer,
            thread_synth,
            todo_compiler,
        }
    }

    pub fn config(&self) -> &HubToCalCompilerConfig {
        &self.cfg
    }

    pub fn store(&self) -> &CompilerLedgerStore {
        &self.store
    }

    pub fn extractor(&self) -> &HubIntentExtractor {
        &self.extractor
    }

    pub fn conflict_analyzer(&self) -> &ScheduleConflictAnalyzer {
        &self.conflict_analyzer
    }

    /// Compile an ordered batch of inbound `aumn-hub` messages into `aumn-cal` proposals, patches,
    /// cancellations, todos, and waiting-on trackers.
    pub async fn compile_batch(
        &self,
        mut events: Vec<InboxEvent>,
        trace: &CausalTraceContext,
    ) -> Result<CompilationBatchReport> {
        events.sort_by_key(|e| e.id);
        let mut report = CompilationBatchReport {
            evaluated_count: events.len(),
            ..Default::default()
        };
        if events.is_empty() {
            return Ok(report);
        }

        let now = now_ms();
        let mut snapshot = self.load_cal_horizon_snapshot(now, trace).await;

        for ev in &events {
            let action = self
                .compile_single_with_snapshot(ev, &mut snapshot, trace)
                .await?;
            match &action {
                MessageCompilationAction::AlreadyProcessed { .. }
                | MessageCompilationAction::IgnoredNoise { .. } => {
                    report.ignored_or_duplicate += 1;
                }
                MessageCompilationAction::EventProposed {
                    cluster_id,
                    cal_event_id,
                    conflict,
                    proposal_markdown,
                    ..
                } => {
                    report.events_proposed += 1;
                    if conflict.severity.requires_user_arbitration() {
                        report.conflicts_detected += 1;
                        report.generated_wakeups.push(build_conflict_wakeup(
                            cluster_id,
                            cal_event_id.as_deref(),
                            ev.id,
                            conflict,
                            proposal_markdown,
                            trace,
                            now,
                        ));
                    }
                }
                MessageCompilationAction::EventPatched {
                    cluster_id,
                    cal_event_id,
                    conflict,
                    ..
                } => {
                    report.events_patched_deduped += 1;
                    if conflict.severity.requires_user_arbitration() {
                        report.conflicts_detected += 1;
                        report.generated_wakeups.push(build_conflict_wakeup(
                            cluster_id,
                            cal_event_id.as_deref(),
                            ev.id,
                            conflict,
                            "Updated meeting proposal introduces a schedule conflict.",
                            trace,
                            now,
                        ));
                    }
                }
                MessageCompilationAction::EventCancelled { .. } => {
                    report.events_cancelled += 1;
                }
                MessageCompilationAction::TodoProposed { .. } => {
                    report.todos_proposed += 1;
                }
                MessageCompilationAction::WaitingTrackerRegistered { .. } => {
                    report.waiting_trackers_created += 1;
                }
            }
            report.actions.push(action);
        }

        Ok(report)
    }

    async fn load_cal_horizon_snapshot(
        &self,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> CalHorizonSnapshot {
        if !self.client.config().cal.enabled {
            return CalHorizonSnapshot {
                events: Vec::new(),
                workdays: Vec::new(),
                goals: Vec::new(),
            };
        }
        let from_ms = now_ms.saturating_sub(12 * 3_600_000);
        let to_ms = now_ms.saturating_add(self.cfg.conflict_lookahead_days.max(3) * DAY_MS);

        let events = self
            .client
            .list_cal_events(from_ms, to_ms, Some(&["confirmed", "tentative"]), trace)
            .await
            .unwrap_or_default();

        let tz = jiff::tz::TimeZone::get(&self.cfg.timezone).unwrap_or(jiff::tz::TimeZone::UTC);
        let workdays = match (
            jiff::Timestamp::from_millisecond(from_ms).ok(),
            jiff::Timestamp::from_millisecond(to_ms).ok(),
        ) {
            (Some(s), Some(e)) => {
                let d1 = s.to_zoned(tz.clone()).date().to_string();
                let d2 = e.to_zoned(tz).date().to_string();
                self.client
                    .fetch_cal_workdays(&d1, &d2, trace)
                    .await
                    .map(|r| r.days)
                    .unwrap_or_default()
            }
            _ => Vec::new(),
        };

        let goals = self
            .client
            .list_cal_goals(Some("active"), trace)
            .await
            .unwrap_or_default();

        CalHorizonSnapshot {
            events,
            workdays,
            goals,
        }
    }

    async fn compile_single_with_snapshot(
        &self,
        ev: &InboxEvent,
        snapshot: &mut CalHorizonSnapshot,
        trace: &CausalTraceContext,
    ) -> Result<MessageCompilationAction> {
        if !self.cfg.dry_run && self.store.has_processed_hub_event(ev.id)? {
            return Ok(MessageCompilationAction::AlreadyProcessed {
                hub_event_id: ev.id,
            });
        }

        let msg_ts = ev.occurred_at_ms.unwrap_or(ev.received_at_ms);
        let mut intent = self.extractor.extract(ev);

        // Fetch recent clusters for thread anaphora resolution & smart deduplication.
        let lookback_ms = msg_ts.saturating_sub(14 * DAY_MS);
        let recent_clusters = self.store.list_recent_clusters(lookback_ms, 200)?;

        if let Some(cid) = ev.conversation_id.as_deref()
            && let Some(active_thread_cluster) = recent_clusters.iter().find(|c| {
                c.entity_flavor == "event"
                    && c.source == ev.source
                    && c.conversation_id.as_deref() == Some(cid)
                    && c.state != ClusterLifecycleState::DismissedTombstone
                    && c.state != ClusterLifecycleState::Cancelled
                    && (msg_ts.saturating_sub(c.last_message_at_ms)).abs()
                        <= self.cfg.correlator.thread_coalesce_window_ms
            })
        {
            self.thread_synth
                .resolve_anaphora_against_cluster(&mut intent, &ev.body, active_thread_cluster);
        }

        if !intent.kind.is_actionable() || intent.confidence < self.cfg.min_proposal_confidence {
            if !self.cfg.dry_run {
                self.store.record_hub_event_receipt(
                    ev.id,
                    None,
                    "ignored_noise",
                    &trace.trace_id,
                    now_ms(),
                )?;
            }
            return Ok(MessageCompilationAction::IgnoredNoise {
                hub_event_id: ev.id,
                reason: format!(
                    "kind={} confidence={:.2}",
                    intent.kind.as_str(),
                    intent.confidence
                ),
            });
        }

        // Branch A: Waiting-On Commitment Tracker
        if intent.kind == CompiledIntentKind::WaitingOnCommitment {
            return self
                .handle_waiting_commitment(ev, &intent, &snapshot.goals, trace)
                .await;
        }

        let dismissed_hashes = self.store.active_dismissed_simhashes(now_ms())?;
        let decision =
            self.correlator
                .correlate(&intent, msg_ts, &recent_clusters, &dismissed_hashes);

        // Branch B: Action Deadline Todo
        if intent.kind == CompiledIntentKind::ActionDeadlineTodo {
            return self
                .handle_todo_intent(ev, &intent, decision, &snapshot.goals, trace)
                .await;
        }

        // Branch C: Meeting Lifecycle (Create / Update-Patch / Cancel / Suppress)
        match decision {
            CorrelationDecision::SuppressNoOp { reason } => {
                if !self.cfg.dry_run {
                    self.store.record_hub_event_receipt(
                        ev.id,
                        None,
                        "suppressed_noop",
                        &trace.trace_id,
                        now_ms(),
                    )?;
                }
                Ok(MessageCompilationAction::IgnoredNoise {
                    hub_event_id: ev.id,
                    reason,
                })
            }
            CorrelationDecision::CreateNewCluster {
                cluster_id,
                title_simhash,
            } => {
                self.materialize_new_meeting_cluster(
                    ev,
                    &intent,
                    cluster_id,
                    title_simhash,
                    msg_ts,
                    snapshot,
                    trace,
                )
                .await
            }
            CorrelationDecision::UpdateExistingCluster {
                cluster_id,
                matched_reason,
                time_shifted,
                location_enriched,
                new_confidence,
            } => {
                self.materialize_updated_meeting_cluster(
                    ev,
                    &intent,
                    &cluster_id,
                    matched_reason,
                    time_shifted,
                    location_enriched,
                    new_confidence,
                    msg_ts,
                    snapshot,
                    trace,
                )
                .await
            }
            CorrelationDecision::CancelExistingCluster {
                cluster_id,
                matched_reason: _,
            } => {
                self.materialize_cancelled_meeting_cluster(ev, &cluster_id, snapshot, trace)
                    .await
            }
        }
    }

    async fn handle_waiting_commitment(
        &self,
        ev: &InboxEvent,
        intent: &ExtractedHubIntent,
        goals: &[CalGoal],
        trace: &CausalTraceContext,
    ) -> Result<MessageCompilationAction> {
        let now = now_ms();
        let tracker = self.todo_compiler.compile_waiting_tracker(intent, goals, now);
        let mut synced_to_cal = false;

        if !self.cfg.dry_run {
            self.store.upsert_waiting_tracker(&tracker, now)?;
            if self.client.config().cal.enabled {
                let sync_json = tracker.to_cal_tracking_sync_json();
                let res = self
                    .client
                    .sync_cal_tracking_resilient(
                        sync_json,
                        &tracker.item_id,
                        Some(format!("trilogy_wait_sync:{}", tracker.item_id)),
                        trace,
                    )
                    .await?;
                synced_to_cal = res.is_live();
            }
            self.store.record_hub_event_receipt(
                ev.id,
                Some(&tracker.item_id),
                "waiting_tracker_registered",
                &trace.trace_id,
                now,
            )?;
        }

        Ok(MessageCompilationAction::WaitingTrackerRegistered {
            hub_event_id: ev.id,
            tracker,
            synced_to_cal,
        })
    }

    async fn handle_todo_intent(
        &self,
        ev: &InboxEvent,
        intent: &ExtractedHubIntent,
        decision: CorrelationDecision,
        goals: &[CalGoal],
        trace: &CausalTraceContext,
    ) -> Result<MessageCompilationAction> {
        let cluster_id = match decision {
            CorrelationDecision::CreateNewCluster { cluster_id, .. } => cluster_id,
            CorrelationDecision::UpdateExistingCluster { cluster_id, .. } => {
                if !self.cfg.dry_run {
                    self.store.record_hub_event_receipt(
                        ev.id,
                        Some(&cluster_id),
                        "todo_deduplicated",
                        &trace.trace_id,
                        now_ms(),
                    )?;
                }
                return Ok(MessageCompilationAction::IgnoredNoise {
                    hub_event_id: ev.id,
                    reason: format!("deduplicated into existing todo cluster `{cluster_id}`"),
                });
            }
            _ => {
                return Ok(MessageCompilationAction::IgnoredNoise {
                    hub_event_id: ev.id,
                    reason: "suppressed todo".to_owned(),
                });
            }
        };

        let todo = self.todo_compiler.compile_todo(intent, goals);
        let msg_ts = ev.occurred_at_ms.unwrap_or(ev.received_at_ms);
        let mut cal_todo_id = None;
        let mut queued_offline = false;

        if !self.cfg.dry_run {
            let mut cal_version = None;
            if self.client.config().cal.enabled {
                let outcome = self
                    .client
                    .propose_cal_todo_resilient(
                        todo.to_cal_json(),
                        Some(ev.id),
                        Some(format!("trilogy_todo:{cluster_id}")),
                        trace,
                    )
                    .await?;
                match outcome {
                    ResilientWriteOutcome::Live { value, .. } => {
                        cal_todo_id = Some(value.id);
                        cal_version = Some(value.version);
                    }
                    ResilientWriteOutcome::QueuedOffline { .. } => {
                        queued_offline = true;
                    }
                }
            }

            let due_ms = todo.due_at_ms.unwrap_or(msg_ts);
            let cluster = DraftProposalCluster {
                cluster_id: cluster_id.clone(),
                entity_flavor: "todo".to_owned(),
                source: ev.source.clone(),
                conversation_id: ev.conversation_id.clone(),
                ics_uid: None,
                title: todo.title.clone(),
                title_simhash: compute_bilingual_simhash(&todo.title),
                description: todo.notes.clone(),
                location: None,
                conference_url: None,
                start_at_ms: due_ms,
                end_at_ms: due_ms,
                all_day: false,
                timezone: self.cfg.timezone.clone(),
                priority: todo.priority,
                confidence: todo.confidence,
                peer_confirmations: 0,
                participants: intent.participants.clone(),
                source_hub_ids: vec![ev.id],
                cal_entity_id: cal_todo_id.clone(),
                cal_entity_version: cal_version,
                agent_tracking_id: None,
                state: ClusterLifecycleState::DraftTentative,
                first_message_at_ms: msg_ts,
                last_message_at_ms: msg_ts,
            };
            self.store.upsert_cluster(&cluster)?;
            self.store.record_hub_event_receipt(
                ev.id,
                Some(&cluster_id),
                "todo_proposed",
                &trace.trace_id,
                now_ms(),
            )?;
        }

        Ok(MessageCompilationAction::TodoProposed {
            hub_event_id: ev.id,
            cluster_id,
            todo,
            cal_todo_id,
            queued_offline,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn materialize_new_meeting_cluster(
        &self,
        ev: &InboxEvent,
        intent: &ExtractedHubIntent,
        cluster_id: String,
        title_simhash: u64,
        msg_ts: i64,
        snapshot: &mut CalHorizonSnapshot,
        trace: &CausalTraceContext,
    ) -> Result<MessageCompilationAction> {
        let Some(ref temporal) = intent.temporal else {
            return Ok(MessageCompilationAction::IgnoredNoise {
                hub_event_id: ev.id,
                reason: "meeting intent missing temporal anchor".to_owned(),
            });
        };

        let conflict = self.conflict_analyzer.analyze(
            temporal.start_at_ms,
            temporal.end_at_ms,
            temporal.all_day,
            intent.physical_location.as_deref(),
            None,
            &temporal.timezone,
            &snapshot.events,
            &snapshot.workdays,
            None,
        );

        let location = intent
            .conference_url
            .clone()
            .or_else(|| intent.physical_location.clone());
        let mut cluster = DraftProposalCluster {
            cluster_id: cluster_id.clone(),
            entity_flavor: "event".to_owned(),
            source: ev.source.clone(),
            conversation_id: ev.conversation_id.clone(),
            ics_uid: intent.ics_invite.as_ref().and_then(|i| i.uid.clone()),
            title: intent.synthesized_title.clone(),
            title_simhash,
            description: intent.summary_notes.clone(),
            location: location.clone(),
            conference_url: intent.conference_url.clone(),
            start_at_ms: temporal.start_at_ms,
            end_at_ms: temporal.end_at_ms,
            all_day: temporal.all_day,
            timezone: temporal.timezone.clone(),
            priority: intent.priority,
            confidence: intent.confidence,
            peer_confirmations: 0,
            participants: intent.participants.clone(),
            source_hub_ids: vec![ev.id],
            cal_entity_id: None,
            cal_entity_version: None,
            agent_tracking_id: None,
            state: ClusterLifecycleState::DraftTentative,
            first_message_at_ms: msg_ts,
            last_message_at_ms: msg_ts,
        };

        let proposal_markdown = ThreadContextSynthesizer::render_proposal_markdown(&cluster, &conflict);
        let mut queued_offline = false;

        if !self.cfg.dry_run {
            if self.client.config().cal.enabled {
                let req = ProposalCalendarRequest {
                    title: cluster.title.clone(),
                    description: Some(cluster.description.clone()),
                    location,
                    category: intent.category.clone(),
                    event_kind: "span".to_owned(),
                    all_day: cluster.all_day,
                    start_at_ms: cluster.start_at_ms,
                    end_at_ms: cluster.end_at_ms,
                    timezone: cluster.timezone.clone(),
                    confidence: Some(cluster.confidence),
                    source_inbox_id: Some(ev.id),
                    external_id: Some(cluster.cluster_id.clone()),
                };
                let outcome = self
                    .client
                    .propose_cal_event_resilient(
                        &req,
                        Some(format!("trilogy_propose:{}", cluster.cluster_id)),
                        trace,
                    )
                    .await?;
                match outcome {
                    ResilientWriteOutcome::Live { value, .. } => {
                        cluster.cal_entity_id = Some(value.id.clone());
                        cluster.cal_entity_version = Some(value.version);
                        snapshot.events.push(value);
                    }
                    ResilientWriteOutcome::QueuedOffline { .. } => {
                        queued_offline = true;
                    }
                }
            }
            self.store.upsert_cluster(&cluster)?;
            self.store.record_hub_event_receipt(
                ev.id,
                Some(&cluster.cluster_id),
                "event_proposed",
                &trace.trace_id,
                now_ms(),
            )?;
        }

        Ok(MessageCompilationAction::EventProposed {
            hub_event_id: ev.id,
            cluster_id,
            cal_event_id: cluster.cal_entity_id,
            queued_offline,
            conflict,
            proposal_markdown,
        })
    }

    #[allow(clippy::too_many_arguments)]
    async fn materialize_updated_meeting_cluster(
        &self,
        ev: &InboxEvent,
        intent: &ExtractedHubIntent,
        cluster_id: &str,
        matched_reason: String,
        time_shifted: bool,
        location_enriched: bool,
        new_confidence: f64,
        msg_ts: i64,
        snapshot: &mut CalHorizonSnapshot,
        trace: &CausalTraceContext,
    ) -> Result<MessageCompilationAction> {
        let Some(mut cluster) = self.store.get_cluster(cluster_id)? else {
            return Ok(MessageCompilationAction::IgnoredNoise {
                hub_event_id: ev.id,
                reason: format!("cluster `{cluster_id}` vanished before update"),
            });
        };

        ProposalDraftCorrelator::apply_merge_into_cluster(&mut cluster, intent, msg_ts, new_confidence);

        let conflict = self.conflict_analyzer.analyze(
            cluster.start_at_ms,
            cluster.end_at_ms,
            cluster.all_day,
            cluster.location.as_deref(),
            cluster.cal_entity_id.as_deref(),
            &cluster.timezone,
            &snapshot.events,
            &snapshot.workdays,
            None,
        );

        let mut queued_offline = false;
        if !self.cfg.dry_run {
            if self.client.config().cal.enabled
                && (time_shifted || location_enriched)
                && let Some(cal_id) = cluster.cal_entity_id.clone()
            {
                let version = cluster.cal_entity_version.unwrap_or(1);
                let patch = PatchCalendarRequest {
                    version: Some(version),
                    title: Some(cluster.title.clone()),
                    description: Some(cluster.description.clone()),
                    location: Some(cluster.conference_url.clone().or_else(|| cluster.location.clone())),
                    start_at_ms: Some(cluster.start_at_ms),
                    end_at_ms: Some(cluster.end_at_ms),
                    start_date: None,
                    end_date: None,
                    status: None,
                };
                let outcome = self
                    .client
                    .patch_cal_event_resilient(
                        &cal_id,
                        version,
                        &patch,
                        Some(format!("trilogy_patch:{cal_id}:hub_{}", ev.id)),
                        trace,
                    )
                    .await?;
                match outcome {
                    ResilientWriteOutcome::Live { value, .. } => {
                        cluster.cal_entity_version = Some(value.version);
                        if let Some(slot) = snapshot.events.iter_mut().find(|e| e.id == value.id) {
                            *slot = value;
                        }
                    }
                    ResilientWriteOutcome::QueuedOffline { .. } => {
                        queued_offline = true;
                    }
                }
            }
            self.store.upsert_cluster(&cluster)?;
            self.store.record_hub_event_receipt(
                ev.id,
                Some(&cluster.cluster_id),
                "event_patched",
                &trace.trace_id,
                now_ms(),
            )?;
        }

        Ok(MessageCompilationAction::EventPatched {
            hub_event_id: ev.id,
            cluster_id: cluster.cluster_id,
            cal_event_id: cluster.cal_entity_id,
            matched_reason,
            time_shifted,
            location_enriched,
            queued_offline,
            conflict,
        })
    }

    async fn materialize_cancelled_meeting_cluster(
        &self,
        ev: &InboxEvent,
        cluster_id: &str,
        snapshot: &mut CalHorizonSnapshot,
        trace: &CausalTraceContext,
    ) -> Result<MessageCompilationAction> {
        let Some(mut cluster) = self.store.get_cluster(cluster_id)? else {
            return Ok(MessageCompilationAction::IgnoredNoise {
                hub_event_id: ev.id,
                reason: format!("cluster `{cluster_id}` missing for cancellation"),
            });
        };
        cluster.state = ClusterLifecycleState::Cancelled;
        if !cluster.source_hub_ids.contains(&ev.id) {
            cluster.source_hub_ids.push(ev.id);
        }

        let mut queued_offline = false;
        if !self.cfg.dry_run {
            if self.client.config().cal.enabled
                && let Some(cal_id) = cluster.cal_entity_id.clone()
            {
                let ver = cluster.cal_entity_version.unwrap_or(1);
                let outcome = self
                    .client
                    .transition_cal_event_resilient(
                        &cal_id,
                        "cancel",
                        ver,
                        None,
                        Some(&format!("cancelled via aumn-hub message #{}", ev.id)),
                        Some(format!("trilogy_cancel:{cal_id}:hub_{}", ev.id)),
                        trace,
                    )
                    .await?;
                match outcome {
                    ResilientWriteOutcome::Live { value, .. } => {
                        cluster.cal_entity_version = Some(value.version);
                        snapshot.events.retain(|e| e.id != cal_id);
                    }
                    ResilientWriteOutcome::QueuedOffline { .. } => {
                        queued_offline = true;
                    }
                }
            }
            self.store.upsert_cluster(&cluster)?;
            self.store.record_hub_event_receipt(
                ev.id,
                Some(&cluster.cluster_id),
                "event_cancelled",
                &trace.trace_id,
                now_ms(),
            )?;
        }

        Ok(MessageCompilationAction::EventCancelled {
            hub_event_id: ev.id,
            cluster_id: cluster.cluster_id,
            cal_event_id: cluster.cal_entity_id,
            queued_offline,
        })
    }
}

fn build_conflict_wakeup(
    cluster_id: &str,
    cal_event_id: Option<&str>,
    hub_event_id: i64,
    conflict: &ScheduleConflictReport,
    markdown_summary: &str,
    trace: &CausalTraceContext,
    now_ms: i64,
) -> AgentWakeupEnvelope {
    let mut refs = vec![format!("aumn-hub:{hub_event_id}")];
    if let Some(eid) = cal_event_id {
        refs.push(format!("event:{eid}"));
    }
    for col in &conflict.colliding_events {
        refs.push(format!("event:{}", col.event_id));
    }
    let severity = if conflict.severity == ConflictSeverity::HardConfirmedConflict {
        WakeupSeverity::Urgent
    } else {
        WakeupSeverity::Notice
    };
    AgentWakeupEnvelope {
        wakeup_id: format!("wk_conf_{}", Uuid::now_v7().simple()),
        dedup_key: format!("trilogy_conflict:{cluster_id}:{}", conflict.requested_start_ms),
        source_service: "aumn-agent".to_owned(),
        trigger_kind: WakeupTriggerKind::ScheduleConflict,
        severity,
        headline: format!(
            "Schedule Conflict ({}) on Proposal `{cluster_id}`",
            conflict.severity.as_str()
        ),
        markdown_summary: markdown_summary.to_owned(),
        entity_refs: refs,
        payload: serde_json::to_value(conflict).unwrap_or_default(),
        created_at_ms: now_ms,
        trace_context: Some(trace.clone()),
    }
}
