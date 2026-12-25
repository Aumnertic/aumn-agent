//! Supervised Trilogy Reconciliation & Closed-Loop Federation Daemon (`TrilogyFederationDaemon`).
//!
//! Unites all 4 Trilogy layers into a single thread-safe runtime handle:
//! - Layer 1: [`TrilogyDualClient`] & [`TrilogyStreamMultiplexer`]
//! - Layer 2: [`HubToCalCompiler`] & [`CompilerLedgerStore`]
//! - Layer 3: [`MeetingLifecycleEngine`] & [`NegotiationStateMachine`]
//! - Layer 4: [`TrilogyDriftDetector`], [`TrilogyStateHealer`], [`FocusDndSynchronizer`],
//!   [`SlaEscalationEngine`], and [`UnifiedBriefingCompiler`].

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::drift_detector::{DriftAuditReport, ThreeWayWorldSnapshot, TrilogyDriftDetector};
use super::focus_dnd_sync::{ActiveGateStatus, FocusDndConfig, FocusDndSynchronizer};
use super::sla_escalator::{SlaAuditSweepReport, SlaEscalationEngine, SlaPolicyConfig};
use super::state_healer::{ReconciliationExecutionReport, TrilogyStateHealer};
use super::unified_briefing::{
    BriefingSynthesisInputs, TrilogyBriefingEdition, UnifiedBriefingCompiler,
    UnifiedTrilogyBriefing,
};
use crate::store::now_ms;
use crate::trilogy_federation::inbox_to_cal::{
    CompilationBatchReport, CompilerLedgerStore, HubToCalCompiler, HubToCalCompilerConfig,
};
use crate::trilogy_federation::meeting_loop::{
    MeetingLifecycleConfig, MeetingLifecycleEngine, NegotiationStateMachine, PreMeetingSweepOutcome,
};
use crate::trilogy_federation::transport::{
    AgentWakeupEnvelope, CausalLineageLedger, CausalTraceContext, FederationCircuitMatrix,
    FederationCursorStore, FederationOutboxStore, MultiplexerConfig, TransportHealthOverview,
    TrilogyDualClient, TrilogyStreamMultiplexer, TrilogyTransportConfig, UnifiedTrilogyEvent,
};

const DAY_MS: i64 = 86_400_000;

/// Top-level configuration for [`TrilogyFederationDaemon`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TrilogyDaemonConfig {
    pub transport: TrilogyTransportConfig,
    pub multiplexer: MultiplexerConfig,
    pub compiler: HubToCalCompilerConfig,
    pub meeting_loop: MeetingLifecycleConfig,
    pub focus_dnd: FocusDndConfig,
    pub sla: SlaPolicyConfig,
    pub reconcile_interval_secs: u64,
    pub sla_sweep_interval_secs: u64,
    pub pre_meeting_sweep_interval_secs: u64,
}

/// Complete cycle outcome returned by [`TrilogyFederationDaemon::run_maintenance_cycle`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DaemonMaintenanceReport {
    pub dnd_gate: ActiveGateStatus,
    pub drift_audit: DriftAuditReport,
    pub reconciliation: ReconciliationExecutionReport,
    pub sla_report: SlaAuditSweepReport,
    pub pre_meeting: PreMeetingSweepOutcome,
    pub emitted_wakeups: Vec<AgentWakeupEnvelope>,
}

/// Unified Trilogy Closed-Loop Federation Runtime shared between background tasks and the 12 Agent Tools.
#[derive(Clone)]
pub struct TrilogyFederationDaemon {
    cfg: Arc<TrilogyDaemonConfig>,
    client: TrilogyDualClient,
    multiplexer: TrilogyStreamMultiplexer,
    compiler: HubToCalCompiler,
    lifecycle: MeetingLifecycleEngine,
    drift_detector: TrilogyDriftDetector,
    healer: TrilogyStateHealer,
    focus_dnd: FocusDndSynchronizer,
    sla_engine: SlaEscalationEngine,
    briefing_compiler: UnifiedBriefingCompiler,
}

impl TrilogyFederationDaemon {
    /// Construct an isolated in-memory Trilogy runtime (ideal for ephemeral workers and integration tests).
    pub fn new_in_memory(mut cfg: TrilogyDaemonConfig) -> Result<Self> {
        normalize_daemon_intervals(&mut cfg);
        let cursors = FederationCursorStore::open_in_memory()?;
        let outbox = FederationOutboxStore::open_in_memory()?;
        let circuits = Arc::new(FederationCircuitMatrix::default());
        let lineage = Arc::new(CausalLineageLedger::new(2048));
        let client = TrilogyDualClient::new(cfg.transport.clone(), cursors, outbox, circuits, lineage)?;
        let multiplexer = TrilogyStreamMultiplexer::new(client.clone(), cfg.multiplexer.clone());
        let ledger = CompilerLedgerStore::open_in_memory()?;
        let compiler = HubToCalCompiler::new(cfg.compiler.clone(), client.clone(), ledger.clone());
        let negotiations = NegotiationStateMachine::open_in_memory()?;
        let lifecycle = MeetingLifecycleEngine::new(
            cfg.meeting_loop.clone(),
            client.clone(),
            ledger.clone(),
            negotiations,
        )?;
        let healer = TrilogyStateHealer::new(client.clone(), ledger)?;
        let focus_dnd = FocusDndSynchronizer::new(cfg.focus_dnd.clone(), client.clone())?;
        let sla_engine = SlaEscalationEngine::new(cfg.sla.clone())?;

        Ok(Self {
            cfg: Arc::new(cfg),
            client,
            multiplexer,
            compiler,
            lifecycle,
            drift_detector: TrilogyDriftDetector::default(),
            healer,
            focus_dnd,
            sla_engine,
            briefing_compiler: UnifiedBriefingCompiler,
        })
    }

    /// Construct a persistent WAL SQLite-backed Trilogy runtime rooted at `db_path` (e.g. `agent.db`).
    pub fn open_persistent(mut cfg: TrilogyDaemonConfig, db_path: impl AsRef<Path>) -> Result<Self> {
        normalize_daemon_intervals(&mut cfg);
        let p = db_path.as_ref();
        let cursors = FederationCursorStore::open(p)?;
        let outbox = FederationOutboxStore::open(p)?;
        let circuits = Arc::new(FederationCircuitMatrix::default());
        let lineage = Arc::new(CausalLineageLedger::new(4096));
        let client = TrilogyDualClient::new(cfg.transport.clone(), cursors, outbox, circuits, lineage)?;
        let multiplexer = TrilogyStreamMultiplexer::new(client.clone(), cfg.multiplexer.clone());
        let ledger = CompilerLedgerStore::open(p)?;
        let compiler = HubToCalCompiler::new(cfg.compiler.clone(), client.clone(), ledger.clone());
        let negotiations = NegotiationStateMachine::open(p)?;
        let lifecycle = MeetingLifecycleEngine::open_with_db_path(
            cfg.meeting_loop.clone(),
            client.clone(),
            ledger.clone(),
            negotiations,
            p,
        )?;
        let healer = TrilogyStateHealer::open_with_db_path(client.clone(), ledger, p)?;
        let focus_dnd = FocusDndSynchronizer::open_with_db_path(cfg.focus_dnd.clone(), client.clone(), p)?;
        let sla_engine = SlaEscalationEngine::open_with_db_path(cfg.sla.clone(), p)?;

        Ok(Self {
            cfg: Arc::new(cfg),
            client,
            multiplexer,
            compiler,
            lifecycle,
            drift_detector: TrilogyDriftDetector::default(),
            healer,
            focus_dnd,
            sla_engine,
            briefing_compiler: UnifiedBriefingCompiler,
        })
    }

    pub fn config(&self) -> &TrilogyDaemonConfig { &self.cfg }
    pub fn client(&self) -> &TrilogyDualClient { &self.client }
    pub fn multiplexer(&self) -> &TrilogyStreamMultiplexer { &self.multiplexer }
    pub fn compiler(&self) -> &HubToCalCompiler { &self.compiler }
    pub fn lifecycle(&self) -> &MeetingLifecycleEngine { &self.lifecycle }
    pub fn healer(&self) -> &TrilogyStateHealer { &self.healer }
    pub fn focus_dnd(&self) -> &FocusDndSynchronizer { &self.focus_dnd }
    pub fn sla_engine(&self) -> &SlaEscalationEngine { &self.sla_engine }

    /// Capture a live 3-way snapshot across `agent.db`, `aumn-cal`, and `aumn-hub`.
    pub async fn capture_world_snapshot(
        &self,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<ThreeWayWorldSnapshot> {
        let agent_clusters = self
            .compiler
            .store()
            .list_recent_clusters(now_ms.saturating_sub(30 * DAY_MS), 500)?;
        let agent_waiting_trackers = self.compiler.store().list_active_waiting_trackers()?;
        let agent_cursors = self.client.cursors().list_cursors()?;
        let agent_outbox = self.client.outbox().summary()?;

        let (cal_events, cal_todos, cal_tracked_items) = if self.client.config().cal.enabled {
            let evs = self
                .client
                .list_cal_events(
                    now_ms.saturating_sub(7 * DAY_MS),
                    now_ms.saturating_add(30 * DAY_MS),
                    None,
                    trace,
                )
                .await
                .unwrap_or_default();
            let tds = self.client.list_cal_todos(None, None, trace).await.unwrap_or_default();
            let trks = self
                .client
                .fetch_cal_sync_delta(0, trace)
                .await
                .map(|d| d.tracked_items)
                .unwrap_or_default();
            (evs, tds, trks)
        } else {
            (Vec::new(), Vec::new(), Vec::new())
        };

        let (hub_conversations, hub_remote_cursor) = if self.client.config().hub.enabled {
            let convs = self
                .client
                .list_hub_conversations(None, None, 200, trace)
                .await
                .unwrap_or_default();
            let cur = self
                .client
                .get_hub_cursor(&self.client.config().hub_consumer_id, trace)
                .await
                .ok();
            (convs, cur)
        } else {
            (Vec::new(), None)
        };

        Ok(ThreeWayWorldSnapshot {
            agent_clusters,
            agent_waiting_trackers,
            agent_cursors,
            agent_outbox,
            cal_events,
            cal_todos,
            cal_tracked_items,
            hub_conversations,
            hub_remote_cursor,
            captured_at_ms: now_ms,
        })
    }

    /// Run 3-way drift detection and execute (or `dry_run` preview) the deterministic healing plan.
    pub async fn run_reconciliation(
        &self,
        dry_run: bool,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<(DriftAuditReport, ReconciliationExecutionReport)> {
        let world = self.capture_world_snapshot(now_ms, trace).await?;
        let audit = self.drift_detector.detect(&world);
        let plan = self.healer.build_plan(&audit);
        let exec = self
            .healer
            .execute_plan(&audit, &plan, &world, dry_run, trace)
            .await?;
        Ok((audit, exec))
    }

    /// Compile an on-demand Morning or Evening 3-service Unified Briefing.
    pub async fn compile_unified_briefing(
        &self,
        edition: TrilogyBriefingEdition,
        date_override: Option<&str>,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<UnifiedTrilogyBriefing> {
        let world = self.capture_world_snapshot(now_ms, trace).await?;
        let drift_report = self.drift_detector.detect(&world);
        let dnd_gate = self
            .focus_dnd
            .evaluate_gate_from_events(&world.cal_events, now_ms);

        let (cal_goals, cal_workdays) = if self.client.config().cal.enabled {
            let goals = self
                .client
                .list_cal_goals(Some("active"), trace)
                .await
                .unwrap_or_default();
            let tz = jiff::tz::TimeZone::get(&self.cfg.compiler.timezone)
                .unwrap_or(jiff::tz::TimeZone::UTC);
            let d1 = jiff::Timestamp::from_millisecond(now_ms)
                .map(|t| t.to_zoned(tz.clone()).date().to_string())
                .unwrap_or_default();
            let d2 = jiff::Timestamp::from_millisecond(now_ms + 2 * DAY_MS)
                .map(|t| t.to_zoned(tz).date().to_string())
                .unwrap_or_default();
            let wd = self
                .client
                .fetch_cal_workdays(&d1, &d2, trace)
                .await
                .map(|w| w.days)
                .unwrap_or_default();
            (goals, wd)
        } else {
            (Vec::new(), Vec::new())
        };

        let (hub_backlog, hub_recent) = if self.client.config().hub.enabled {
            let bl = self
                .client
                .get_hub_backlog(&self.client.config().hub_consumer_id, trace)
                .await
                .ok();
            let page = self
                .client
                .fetch_hub_page(None, None, None, None, None, Some("mute"), 50, trace)
                .await
                .map(|p| p.events)
                .unwrap_or_default();
            (bl, page)
        } else {
            (None, Vec::new())
        };

        let sla = self.sla_engine.audit_all(
            &hub_recent,
            &world.cal_events,
            &world.cal_todos,
            &world.agent_waiting_trackers,
            now_ms,
            trace,
        )?;

        Ok(self.briefing_compiler.compile(BriefingSynthesisInputs {
            edition,
            date_override,
            timezone: &self.cfg.compiler.timezone,
            min_focus_window_mins: 45,
            cal_events: &world.cal_events,
            cal_workdays: &cal_workdays,
            cal_todos: &world.cal_todos,
            cal_goals: &cal_goals,
            hub_backlog: hub_backlog.as_ref(),
            hub_recent_events: &hub_recent,
            waiting_trackers: &world.agent_waiting_trackers,
            sla_findings: &sla.findings,
            dnd_gate,
            drift_report: Some(&drift_report),
            now_ms,
        }))
    }

    /// Process a single [`UnifiedTrilogyEvent`] emitted by [`TrilogyStreamMultiplexer`] through
    /// negotiation reply matching and `HubToCalCompiler`.
    pub async fn handle_stream_event(
        &self,
        stream_event: UnifiedTrilogyEvent,
    ) -> Result<Option<CompilationBatchReport>> {
        let now = now_ms();
        match stream_event {
            UnifiedTrilogyEvent::HubBreakGlassMessage { event, trace } => {
                let _ = self
                    .lifecycle
                    .process_inbound_negotiation_reply(&event, now, &trace)
                    .await;
                let rep = self.compiler.compile_batch(vec![*event], &trace).await?;
                Ok(Some(rep))
            }
            UnifiedTrilogyEvent::HubMessageBatch { events, trace, .. } => {
                for ev in &events {
                    let _ = self
                        .lifecycle
                        .process_inbound_negotiation_reply(ev, now, &trace)
                        .await;
                }
                let rep = self.compiler.compile_batch(events, &trace).await?;
                Ok(Some(rep))
            }
            UnifiedTrilogyEvent::CalEntityDelta { delta, .. } => {
                let _ = self.focus_dnd.evaluate_gate_from_events(&delta.events, now);
                Ok(None)
            }
            _ => Ok(None),
        }
    }

    /// Execute a full maintenance pass: Focus/DND sync + 3-way Drift Reconciliation + SLA Watchdog + T-30m Dossiers.
    pub async fn run_maintenance_cycle(&self, now_ms: i64) -> Result<DaemonMaintenanceReport> {
        let trace = self.client.new_trace("trilogy_maintenance_cycle", None);
        let world = self.capture_world_snapshot(now_ms, &trace).await?;

        let dnd_gate = self
            .focus_dnd
            .sync_with_services(&world.cal_events, &world.hub_conversations, now_ms, &trace)
            .await?;

        let drift_audit = self.drift_detector.detect(&world);
        let plan = self.healer.build_plan(&drift_audit);
        let reconciliation = self
            .healer
            .execute_plan(&drift_audit, &plan, &world, false, &trace)
            .await?;

        let hub_recent = if self.client.config().hub.enabled {
            self.client
                .fetch_hub_page(None, None, None, None, None, Some("mute"), 50, &trace)
                .await
                .map(|p| p.events)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let sla_report = self.sla_engine.audit_all(
            &hub_recent,
            &world.cal_events,
            &world.cal_todos,
            &world.agent_waiting_trackers,
            now_ms,
            &trace,
        )?;
        let pre_meeting = self.lifecycle.run_pre_meeting_sweep(now_ms, &trace).await?;

        let mut emitted_wakeups = Vec::new();
        emitted_wakeups.extend(sla_report.emitted_wakeups.iter().cloned());
        emitted_wakeups.extend(pre_meeting.wakeups.iter().cloned());

        Ok(DaemonMaintenanceReport {
            dnd_gate,
            drift_audit,
            reconciliation,
            sla_report,
            pre_meeting,
            emitted_wakeups,
        })
    }

    /// Run the background Trilogy supervisor loop until `shutdown` is cancelled.
    pub async fn run_until_cancelled(
        self,
        wakeup_sink: Option<mpsc::Sender<AgentWakeupEnvelope>>,
        shutdown: CancellationToken,
    ) -> Result<()> {
        let (ev_tx, mut ev_rx) = mpsc::channel::<UnifiedTrilogyEvent>(256);
        let mux = self.multiplexer.clone();
        let mux_sd = shutdown.clone();
        tokio::spawn(async move {
            let _ = mux.run_until_cancelled(ev_tx, mux_sd).await;
        });

        let mut maint_timer = tokio::time::interval(Duration::from_secs(
            self.cfg.reconcile_interval_secs.max(15),
        ));
        maint_timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                Some(ev) = ev_rx.recv() => {
                    if let Ok(Some(batch_rep)) = self.handle_stream_event(ev).await
                        && let Some(ref sink) = wakeup_sink
                    {
                        for wk in batch_rep.generated_wakeups {
                            let _ = sink.send(wk).await;
                        }
                    }
                }
                _ = maint_timer.tick() => {
                    if let Ok(rep) = self.run_maintenance_cycle(now_ms()).await
                        && let Some(ref sink) = wakeup_sink
                    {
                        for wk in rep.emitted_wakeups {
                            let _ = sink.send(wk).await;
                        }
                    }
                }
            }
        }
        Ok(())
    }

    pub fn health_overview(&self) -> Result<(TransportHealthOverview, ActiveGateStatus)> {
        Ok((
            self.client.diagnostic_snapshot()?,
            self.focus_dnd.current_status(),
        ))
    }
}

fn normalize_daemon_intervals(cfg: &mut TrilogyDaemonConfig) {
    if cfg.reconcile_interval_secs == 0 {
        cfg.reconcile_interval_secs = 120;
    }
    if cfg.sla_sweep_interval_secs == 0 {
        cfg.sla_sweep_interval_secs = 60;
    }
    if cfg.pre_meeting_sweep_interval_secs == 0 {
        cfg.pre_meeting_sweep_interval_secs = 60;
    }
}
