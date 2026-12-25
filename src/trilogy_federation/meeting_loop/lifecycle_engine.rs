//! Unified Cal-to-Agent-to-Hub Meeting Lifecycle Coordinator (`MeetingLifecycleEngine`).
//!
//! Orchestrates the closed-loop temporal lifecycle of every meeting across all 3 services:
//! 1. **Pre-Approval & Conflict Negotiation**: Issues omni-channel interactive approval cards,
//!    verifies Telegram/Slack/Feishu/text callbacks, transitions `aumn-cal` events (`confirm` /
//!    `patch` / `dismiss`), posts counter-proposals to `aumn-hub`, and locks in peer-accepted slots!
//! 2. **T-30m Executive Dossier & Prep Audit**: Runs idempotent T-30m `PreMeetingDossierSynthesizer`
//!    + `MeetingReadinessPlanner` checks and emits `AgentWakeupEnvelope`s without duplicate spam.
//! 3. **T+5m Post-Meeting Recap & Action Distribution**: Parses post-meeting notes and distributes
//!    `CalTodo`s, `WaitingOnTrackerDraft`s, and `aumn-hub` recap follow-up markers.

use std::path::Path;
use std::sync::{Arc, Mutex};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::json;

use super::action_distributor::{ActionDistributionReport, PostMeetingActionDistributor};
use super::agenda_prep_planner::{
    MeetingReadinessAudit, MeetingReadinessPlanner, ReadinessPlannerConfig,
};
use super::approval_cards::{
    ApprovalCardBundle, ApprovalCardDecision, OmniApprovalCardEngine, VerifiedApprovalCallback,
};
use super::dossier_synthesizer::{
    DossierSynthesizerConfig, MeetingExecutiveDossier, PreMeetingDossierSynthesizer,
};
use super::negotiation_fsm::{
    NegotiationSession, NegotiationStateMachine, PeerNegotiationReply,
};
use super::participant_graph::ParticipantHistoryResolver;
use super::post_meeting_notes::PostMeetingNotesParser;
use crate::cal_client::{CalendarEvent, PatchCalendarRequest};
use crate::inbox_client::InboxEvent;
use crate::store::now_ms;
use crate::trilogy_federation::inbox_to_cal::{
    BilingualTemporalParser, CompilerLedgerStore, ScheduleConflictAnalyzer, ScheduleConflictReport,
};
use crate::trilogy_federation::transport::{
    AgentWakeupEnvelope, CausalTraceContext, ResilientWriteOutcome, TrilogyDualClient,
    build_trilogy_provenance_marker,
};

const STAGE_LEDGER_SCHEMA_SQL: &str = "
CREATE TABLE IF NOT EXISTS trilogy_meeting_stage_ledger (
    stage_key           TEXT PRIMARY KEY,
    cal_event_id        TEXT NOT NULL,
    cal_event_version   INTEGER NOT NULL,
    stage_name          TEXT NOT NULL,
    completed_at_ms     INTEGER NOT NULL
);
";

/// Configuration for [`MeetingLifecycleEngine`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MeetingLifecycleConfig {
    pub timezone: String,
    pub self_aliases: Vec<String>,
    pub approval_hmac_secret: String,
    pub approval_card_ttl_ms: i64,
    pub prefer_cjk_messages: bool,
    pub auto_book_prep_blocks: bool,
    pub dossier: DossierSynthesizerConfig,
    pub readiness: ReadinessPlannerConfig,
}

impl Default for MeetingLifecycleConfig {
    fn default() -> Self {
        Self {
            timezone: "Asia/Shanghai".to_owned(),
            self_aliases: Vec::new(),
            approval_hmac_secret: "trilogy-meeting-loop-hmac".to_owned(),
            approval_card_ttl_ms: 48 * 3_600_000,
            prefer_cjk_messages: false,
            auto_book_prep_blocks: false,
            dossier: DossierSynthesizerConfig::default(),
            readiness: ReadinessPlannerConfig::default(),
        }
    }
}

/// Result of executing a user's one-tap approval card callback or numbered quick-reply.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "execution", rename_all = "snake_case")]
pub enum ApprovalExecutionOutcome {
    ConfirmedEvent {
        cal_event_id: String,
        new_version: Option<i64>,
        queued_offline: bool,
        hub_confirmation_draft: Option<String>,
    },
    CounterProposedReschedule {
        cal_event_id: String,
        session: NegotiationSession,
        patched_tentative: bool,
        hub_message_posted: bool,
    },
    DeclinedAndDismissed {
        cal_event_id: String,
        tombstone_recorded: bool,
        queued_offline: bool,
    },
    Snoozed {
        cal_event_id: String,
        snooze_minutes: u32,
        resume_at_ms: i64,
    },
}

/// Summary of a periodic T-30m pre-meeting sweep across upcoming `aumn-cal` events.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PreMeetingSweepOutcome {
    pub inspected_events: usize,
    pub dossiers: Vec<MeetingExecutiveDossier>,
    pub readiness_audits: Vec<MeetingReadinessAudit>,
    pub prep_blocks_booked: usize,
    pub wakeups: Vec<AgentWakeupEnvelope>,
}

/// Unified Cal-to-Agent-to-Hub Meeting Lifecycle Engine.
#[derive(Clone)]
pub struct MeetingLifecycleEngine {
    cfg: MeetingLifecycleConfig,
    client: TrilogyDualClient,
    compiler_ledger: CompilerLedgerStore,
    negotiations: NegotiationStateMachine,
    cards: Arc<OmniApprovalCardEngine>,
    dossier_synth: PreMeetingDossierSynthesizer,
    readiness_planner: MeetingReadinessPlanner,
    notes_parser: PostMeetingNotesParser,
    distributor: PostMeetingActionDistributor,
    conflict_analyzer: ScheduleConflictAnalyzer,
    stage_conn: Arc<Mutex<Connection>>,
}

impl MeetingLifecycleEngine {
    pub fn new(
        cfg: MeetingLifecycleConfig,
        client: TrilogyDualClient,
        compiler_ledger: CompilerLedgerStore,
        negotiations: NegotiationStateMachine,
    ) -> Result<Self> {
        let stage_conn = Connection::open_in_memory().context("open meeting stage SQLite ledger")?;
        Self::with_stage_connection(cfg, client, compiler_ledger, negotiations, stage_conn)
    }

    pub fn open_with_db_path(
        cfg: MeetingLifecycleConfig,
        client: TrilogyDualClient,
        compiler_ledger: CompilerLedgerStore,
        negotiations: NegotiationStateMachine,
        db_path: impl AsRef<Path>,
    ) -> Result<Self> {
        let conn = Connection::open(db_path.as_ref())?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "busy_timeout", 5_000)?;
        Self::with_stage_connection(cfg, client, compiler_ledger, negotiations, conn)
    }

    pub fn with_stage_connection(
        cfg: MeetingLifecycleConfig,
        client: TrilogyDualClient,
        compiler_ledger: CompilerLedgerStore,
        negotiations: NegotiationStateMachine,
        stage_conn: Connection,
    ) -> Result<Self> {
        stage_conn
            .execute_batch(STAGE_LEDGER_SCHEMA_SQL)
            .context("init trilogy_meeting_stage_ledger")?;

        let resolver = ParticipantHistoryResolver::new(4).with_self_aliases(cfg.self_aliases.clone());
        let dossier_synth = PreMeetingDossierSynthesizer::new(cfg.dossier.clone(), resolver);
        let readiness_planner = MeetingReadinessPlanner::new(cfg.readiness.clone());
        let notes_parser = PostMeetingNotesParser::new(BilingualTemporalParser::new(cfg.timezone.clone()))
            .with_self_aliases(cfg.self_aliases.clone());
        let distributor = PostMeetingActionDistributor::new(client.clone(), compiler_ledger.clone());
        let cards = Arc::new(OmniApprovalCardEngine::new(
            cfg.approval_hmac_secret.clone(),
            cfg.approval_card_ttl_ms,
        ));

        Ok(Self {
            cfg,
            client,
            compiler_ledger,
            negotiations,
            cards,
            dossier_synth,
            readiness_planner,
            notes_parser,
            distributor,
            conflict_analyzer: ScheduleConflictAnalyzer::default(),
            stage_conn: Arc::new(Mutex::new(stage_conn)),
        })
    }

    pub fn cards(&self) -> &OmniApprovalCardEngine {
        &self.cards
    }

    pub fn negotiations(&self) -> &NegotiationStateMachine {
        &self.negotiations
    }

    pub fn dossier_synthesizer(&self) -> &PreMeetingDossierSynthesizer {
        &self.dossier_synth
    }

    pub fn readiness_planner(&self) -> &MeetingReadinessPlanner {
        &self.readiness_planner
    }

    /// Create a negotiation session + omni-channel interactive approval card for a conflicting or
    /// tentative `CalendarEvent`.
    pub fn create_approval_card_for_event(
        &self,
        event: &CalendarEvent,
        conflict: &ScheduleConflictReport,
        hub_source: Option<&str>,
        hub_conversation_id: Option<&str>,
        chat_routing_key: Option<&str>,
        now_ms: i64,
    ) -> Result<(NegotiationSession, ApprovalCardBundle)> {
        let session = self.negotiations.start_session(
            &event.id,
            event.version,
            &event.title,
            hub_source,
            hub_conversation_id,
            &event.timezone,
            conflict.recommended_alternatives.clone(),
            now_ms,
        )?;
        let bundle = self.cards.issue_conflict_or_proposal_card(
            &session.session_id,
            chat_routing_key,
            &event.id,
            event.version,
            &event.title,
            conflict,
            now_ms,
        )?;
        Ok((session, bundle))
    }

    /// Verify and execute a Telegram/Slack/Feishu button `callback_data` (`trg:...`) across
    /// `aumn-cal` and `aumn-hub`!
    pub async fn handle_button_callback(
        &self,
        callback_data: &str,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<ApprovalExecutionOutcome> {
        let verified = self.cards.verify_and_consume_callback(callback_data, None, now_ms)?;
        self.execute_verified_decision(verified, now_ms, trace).await
    }

    /// Verify and execute a plain-text numbered quick-reply (`"1"`, `"2"`, `"#handle 2"`).
    pub async fn handle_text_approval_reply(
        &self,
        chat_routing_key: &str,
        reply_text: &str,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<ApprovalExecutionOutcome> {
        let verified =
            self.cards
                .verify_and_consume_text_reply(chat_routing_key, reply_text, None, now_ms)?;
        self.execute_verified_decision(verified, now_ms, trace).await
    }

    async fn execute_verified_decision(
        &self,
        cb: VerifiedApprovalCallback,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<ApprovalExecutionOutcome> {
        match cb.decision {
            ApprovalCardDecision::ConfirmCurrent => {
                let mut new_ver = None;
                let mut queued = false;
                if self.client.config().cal.enabled {
                    let res = self
                        .client
                        .transition_cal_event_resilient(
                            &cb.cal_event_id,
                            "confirm",
                            cb.expected_cal_version,
                            None,
                            Some("confirmed via Trilogy approval card"),
                            Some(format!("approve_confirm:{}:{}", cb.card_handle, cb.expected_cal_version)),
                            trace,
                        )
                        .await?;
                    match res {
                        ResilientWriteOutcome::Live { value, .. } => new_ver = Some(value.version),
                        ResilientWriteOutcome::QueuedOffline { .. } => queued = true,
                    }
                }
                let sess = self.negotiations.mark_confirmed_by_user(
                    &cb.session_id,
                    new_ver.unwrap_or(cb.expected_cal_version + 1),
                    self.cfg.prefer_cjk_messages,
                    now_ms,
                )?;
                Ok(ApprovalExecutionOutcome::ConfirmedEvent {
                    cal_event_id: cb.cal_event_id,
                    new_version: new_ver,
                    queued_offline: queued,
                    hub_confirmation_draft: sess.draft_message,
                })
            }
            ApprovalCardDecision::PickAlternativeSlot { .. } => {
                let slot = cb
                    .chosen_slot
                    .context("PickAlternativeSlot missing chosen_slot")?;
                let mut patched_tentative = false;
                if self.client.config().cal.enabled {
                    let patch = PatchCalendarRequest {
                        version: Some(cb.expected_cal_version),
                        start_at_ms: Some(slot.start_at_ms),
                        end_at_ms: Some(slot.end_at_ms),
                        ..Default::default()
                    };
                    let res = self
                        .client
                        .patch_cal_event_resilient(
                            &cb.cal_event_id,
                            cb.expected_cal_version,
                            &patch,
                            Some(format!("approve_resched:{}", cb.card_handle)),
                            trace,
                        )
                        .await?;
                    patched_tentative = res.is_live();
                }

                let sess = self.negotiations.transition_to_counter_proposal(
                    &cb.session_id,
                    vec![slot],
                    self.cfg.prefer_cjk_messages,
                    now_ms,
                )?;

                let mut hub_posted = false;
                if self.client.config().hub.enabled
                    && let Some(ref conv_id) = sess.hub_conversation_id
                    && let Some(ref draft_msg) = sess.draft_message
                {
                    let meta = build_trilogy_provenance_marker(
                        trace,
                        None,
                        Some(&cb.cal_event_id),
                        None,
                    );
                    let res = self
                        .client
                        .post_hub_followup_marker_resilient(
                            conv_id,
                            &format!("trilogy_counter:{}", sess.session_id),
                            &format!("Reschedule Proposal: {}", sess.event_title),
                            draft_msg,
                            meta,
                            None,
                            trace,
                        )
                        .await?;
                    hub_posted = res.is_live();
                }

                Ok(ApprovalExecutionOutcome::CounterProposedReschedule {
                    cal_event_id: cb.cal_event_id,
                    session: sess,
                    patched_tentative,
                    hub_message_posted: hub_posted,
                })
            }
            ApprovalCardDecision::DeclineAndDismiss => {
                let mut queued = false;
                if self.client.config().cal.enabled {
                    let res = self
                        .client
                        .transition_cal_event_resilient(
                            &cb.cal_event_id,
                            "dismiss",
                            cb.expected_cal_version,
                            None,
                            Some("declined via Trilogy approval card"),
                            Some(format!("approve_dismiss:{}", cb.card_handle)),
                            trace,
                        )
                        .await?;
                    queued = !res.is_live();
                }
                let mut tombstone = false;
                if let Ok(Some(cluster)) = self.compiler_ledger.get_cluster_by_cal_id(&cb.cal_event_id)
                {
                    let _ = self.compiler_ledger.mark_cluster_dismissed(
                        &cluster.cluster_id,
                        14 * 86_400_000,
                        now_ms,
                    );
                    tombstone = true;
                }
                let _ = self.negotiations.mark_declined_by_user(
                    &cb.session_id,
                    self.cfg.prefer_cjk_messages,
                    now_ms,
                );
                Ok(ApprovalExecutionOutcome::DeclinedAndDismissed {
                    cal_event_id: cb.cal_event_id,
                    tombstone_recorded: tombstone,
                    queued_offline: queued,
                })
            }
            ApprovalCardDecision::Snooze { minutes } => {
                Ok(ApprovalExecutionOutcome::Snoozed {
                    cal_event_id: cb.cal_event_id,
                    snooze_minutes: minutes,
                    resume_at_ms: now_ms.saturating_add(i64::from(minutes) * 60_000),
                })
            }
        }
    }

    /// Inspect an inbound `aumn-hub` peer message against active `CounterProposedToPeer` sessions:
    /// if the peer accepted an offered slot, automatically patch & confirm the `aumn-cal` event!
    pub async fn process_inbound_negotiation_reply(
        &self,
        hub_event: &InboxEvent,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<PeerNegotiationReply> {
        let reply = self
            .negotiations
            .evaluate_inbound_peer_reply(hub_event, now_ms)?;

        match &reply {
            PeerNegotiationReply::AcceptedOfferedSlot {
                cal_event_id,
                accepted_slot,
                ..
            } if self.client.config().cal.enabled => {
                if let Ok(current) = self.client.get_cal_event(cal_event_id, trace).await {
                    let mut patch_map = serde_json::Map::new();
                    patch_map.insert("start_at_ms".to_owned(), json!(accepted_slot.start_at_ms));
                    patch_map.insert("end_at_ms".to_owned(), json!(accepted_slot.end_at_ms));
                    let action = if current.status == "tentative" {
                        "confirm"
                    } else {
                        "patch"
                    };
                    if action == "confirm" {
                        let _ = self
                            .client
                            .transition_cal_event_resilient(
                                cal_event_id,
                                "confirm",
                                current.version,
                                Some(patch_map),
                                Some("peer accepted counter-proposed slot in aumn-hub"),
                                Some(format!("peer_accept:{cal_event_id}:{}", hub_event.id)),
                                trace,
                            )
                            .await?;
                    } else {
                        let p = PatchCalendarRequest {
                            version: Some(current.version),
                            start_at_ms: Some(accepted_slot.start_at_ms),
                            end_at_ms: Some(accepted_slot.end_at_ms),
                            ..Default::default()
                        };
                        let _ = self
                            .client
                            .patch_cal_event_resilient(
                                cal_event_id,
                                current.version,
                                &p,
                                Some(format!("peer_accept_patch:{cal_event_id}:{}", hub_event.id)),
                                trace,
                            )
                            .await?;
                    }
                }
            }
            PeerNegotiationReply::DeclinedMeeting { cal_event_id, .. }
                if self.client.config().cal.enabled =>
            {
                if let Ok(current) = self.client.get_cal_event(cal_event_id, trace).await {
                    let _ = self
                        .client
                        .transition_cal_event_resilient(
                            cal_event_id,
                            "cancel",
                            current.version,
                            None,
                            Some("peer cancelled during negotiation"),
                            Some(format!("peer_cancel:{cal_event_id}:{}", hub_event.id)),
                            trace,
                        )
                        .await?;
                }
            }
            _ => {}
        }
        Ok(reply)
    }

    /// Synthesize an on-demand or T-30m [`MeetingExecutiveDossier`] & [`MeetingReadinessAudit`]
    /// for a specific `event_id` by pulling live context from `aumn-cal` and `aumn-hub`.
    pub async fn synthesize_dossier_for_event_id(
        &self,
        event_id: &str,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<(MeetingExecutiveDossier, MeetingReadinessAudit)> {
        let event = self.client.get_cal_event(event_id, trace).await?;
        let day_events = self
            .client
            .list_cal_events(
                event.start_at_ms - 12 * 3_600_000,
                event.end_at_ms + 12 * 3_600_000,
                Some(&["confirmed", "tentative"]),
                trace,
            )
            .await
            .unwrap_or_default();
        let open_todos = self
            .client
            .list_cal_todos(Some("todo"), None, trace)
            .await
            .unwrap_or_default();
        let active_goals = self
            .client
            .list_cal_goals(Some("active"), trace)
            .await
            .unwrap_or_default();
        let hub_messages = if self.client.config().hub.enabled {
            self.client
                .fetch_hub_page(None, None, None, None, None, Some("mute"), 100, trace)
                .await
                .map(|p| p.events)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let waiting_trackers = self
            .compiler_ledger
            .list_active_waiting_trackers()
            .unwrap_or_default();
        let linked_cluster = self
            .compiler_ledger
            .get_cluster_by_cal_id(&event.id)
            .ok()
            .flatten();

        let dossier = self.dossier_synth.synthesize(
            &event,
            linked_cluster.as_ref(),
            &hub_messages,
            &open_todos,
            &active_goals,
            &waiting_trackers,
            now_ms,
        );
        let audit = self.readiness_planner.audit_event(
            &event,
            linked_cluster.as_ref(),
            &day_events,
            &open_todos,
            None,
            now_ms,
        );
        Ok((dossier, audit))
    }

    /// Run a T-30m pre-meeting sweep over upcoming `aumn-cal` events, skipping `(event_id, version)`
    /// pairs whose `t30_dossier` stage was already emitted!
    pub async fn run_pre_meeting_sweep(
        &self,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<PreMeetingSweepOutcome> {
        let mut outcome = PreMeetingSweepOutcome::default();
        if !self.client.config().cal.enabled {
            return Ok(outcome);
        }

        let lead_ms = (self.cfg.dossier.lead_window_mins.max(10) + 5) * 60_000;
        let upcoming = self
            .client
            .list_cal_events(
                now_ms - 12 * 3_600_000,
                now_ms + lead_ms + 6 * 3_600_000,
                Some(&["confirmed", "tentative"]),
                trace,
            )
            .await?;

        let open_todos = self
            .client
            .list_cal_todos(Some("todo"), None, trace)
            .await
            .unwrap_or_default();
        let active_goals = self
            .client
            .list_cal_goals(Some("active"), trace)
            .await
            .unwrap_or_default();
        let hub_messages = if self.client.config().hub.enabled {
            self.client
                .fetch_hub_page(None, None, None, None, None, Some("mute"), 100, trace)
                .await
                .map(|p| p.events)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let waiting_trackers = self.compiler_ledger.list_active_waiting_trackers()?;

        for ev in &upcoming {
            if ev.all_day || ev.title.starts_with("[Prep]") {
                continue;
            }
            let until_ms = ev.start_at_ms - now_ms;
            if !(0..=lead_ms).contains(&until_ms) {
                continue;
            }
            outcome.inspected_events += 1;
            let stage_key = format!("t30:{}:v{}", ev.id, ev.version);
            if self.is_stage_done(&stage_key)? {
                continue;
            }

            let cluster = self.compiler_ledger.get_cluster_by_cal_id(&ev.id)?;
            let dossier = self.dossier_synth.synthesize(
                ev,
                cluster.as_ref(),
                &hub_messages,
                &open_todos,
                &active_goals,
                &waiting_trackers,
                now_ms,
            );
            let audit = self.readiness_planner.audit_event(
                ev,
                cluster.as_ref(),
                &upcoming,
                &open_todos,
                None,
                now_ms,
            );

            if self.cfg.auto_book_prep_blocks
                && let Some(ref prep) = audit.suggested_prep_block
            {
                let req = prep.to_direct_calendar_request(&ev.id, &ev.timezone);
                let booked = self
                    .client
                    .create_direct_cal_event_resilient(
                        &req,
                        Some(format!("trilogy_prep_book:{}", ev.id)),
                        trace,
                    )
                    .await?;
                if booked.is_live() {
                    outcome.prep_blocks_booked += 1;
                }
            }

            outcome.wakeups.push(dossier.to_wakeup_envelope(trace));
            outcome.dossiers.push(dossier);
            outcome.readiness_audits.push(audit);
            self.mark_stage_done(&stage_key, &ev.id, ev.version, "t30_dossier", now_ms)?;
        }

        Ok(outcome)
    }

    /// Parse post-meeting notes/recap and distribute self-owned todos (`aumn-cal`), peer waiting-on
    /// trackers (`agent.db` + `aumn-cal`), and closed-loop recap markers (`aumn-hub`).
    pub async fn process_post_meeting_notes(
        &self,
        event_id: &str,
        notes_text: &str,
        target_hub_conversation_id: Option<&str>,
        trace: &CausalTraceContext,
    ) -> Result<ActionDistributionReport> {
        let event = self.client.get_cal_event(event_id, trace).await?;
        let existing_todos = self
            .client
            .list_cal_todos(Some("todo"), None, trace)
            .await
            .unwrap_or_default();
        let active_goals = self
            .client
            .list_cal_goals(Some("active"), trace)
            .await
            .unwrap_or_default();

        let parsed = self.notes_parser.parse(
            &event.title,
            notes_text,
            event.end_at_ms.max(now_ms()),
            &existing_todos,
        );
        let report = self
            .distributor
            .distribute(
                &event,
                &parsed,
                target_hub_conversation_id,
                &active_goals,
                trace,
            )
            .await?;

        let stage_key = format!("post_notes:{}:v{}", event.id, event.version);
        let _ = self.mark_stage_done(&stage_key, &event.id, event.version, "post_notes", now_ms());
        Ok(report)
    }

    /// Analyze conflict for an existing `aumn-cal` event and issue an interactive reschedule card.
    pub async fn check_and_issue_conflict_card(
        &self,
        event_id: &str,
        chat_routing_key: Option<&str>,
        now_ms: i64,
        trace: &CausalTraceContext,
    ) -> Result<Option<(ScheduleConflictReport, NegotiationSession, ApprovalCardBundle)>> {
        let event = self.client.get_cal_event(event_id, trace).await?;
        let window_events = self
            .client
            .list_cal_events(
                event.start_at_ms - 6 * 3_600_000,
                event.end_at_ms + 72 * 3_600_000,
                Some(&["confirmed", "tentative"]),
                trace,
            )
            .await?;
        let report = self.conflict_analyzer.analyze(
            event.start_at_ms,
            event.end_at_ms,
            event.all_day,
            event.location.as_deref(),
            Some(&event.id),
            &event.timezone,
            &window_events,
            &[],
            None,
        );
        if !report.severity.requires_user_arbitration() {
            return Ok(None);
        }
        let linked = self.compiler_ledger.get_cluster_by_cal_id(&event.id)?;
        let (session, bundle) = self.create_approval_card_for_event(
            &event,
            &report,
            linked.as_ref().map(|c| c.source.as_str()),
            linked.as_ref().and_then(|c| c.conversation_id.as_deref()),
            chat_routing_key,
            now_ms,
        )?;
        Ok(Some((report, session, bundle)))
    }

    fn is_stage_done(&self, stage_key: &str) -> Result<bool> {
        let guard = self.stage_conn.lock().unwrap_or_else(|e| e.into_inner());
        let hit: Option<String> = guard
            .query_row(
                "SELECT stage_key FROM trilogy_meeting_stage_ledger WHERE stage_key = ?1",
                [stage_key],
                |r| r.get(0),
            )
            .optional()?;
        Ok(hit.is_some())
    }

    fn mark_stage_done(
        &self,
        stage_key: &str,
        event_id: &str,
        version: i64,
        stage_name: &str,
        now_ms: i64,
    ) -> Result<()> {
        self.stage_conn.lock().unwrap_or_else(|e| e.into_inner()).execute(
            "INSERT INTO trilogy_meeting_stage_ledger (stage_key, cal_event_id, cal_event_version, stage_name, completed_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT(stage_key) DO NOTHING",
            params![stage_key, event_id, version, stage_name, now_ms],
        )?;
        Ok(())
    }
}
