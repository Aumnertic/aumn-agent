//! 12 Rich `rig_core::tool::Tool` Agent Tools exposing the Trilogy Closed-Loop Federation
//! (`aumn-agent` <-> `aumn-cal` <-> `aumn-hub`) to the main reasoning loop and background patrol workers.

use std::sync::Arc;

use anyhow::{Context, Result, bail};
use rig_agent::AgentBuilder;
use rig_core::tool::{Tool, ToolContext, args_schema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::daemon::TrilogyFederationDaemon;
use super::focus_dnd_sync::NotificationGateMode;
use super::unified_briefing::TrilogyBriefingEdition;
use crate::store::now_ms;
use crate::tools::{AgentToolError, parse_flexible_time_ms};
use crate::trilogy_federation::inbox_to_cal::HubToCalCompiler;
use crate::trilogy_federation::transport::{
    OutboxEntryStatus, TrilogyEntityUri, TrilogyServiceId,
};

/// Canonical names of all 12 Trilogy Agent Tools registered on an [`AgentBuilder`].
pub const TRILOGY_AGENT_TOOL_NAMES: &[&str] = &[
    TrilogyStatusTool::NAME,
    TrilogyCompileInboxTool::NAME,
    TrilogyResolveConflictTool::NAME,
    TrilogyMeetingDossierTool::NAME,
    TrilogyApprovalActionTool::NAME,
    TrilogyDistributeNotesTool::NAME,
    TrilogyUnifiedBriefingTool::NAME,
    TrilogyReconcileDriftTool::NAME,
    TrilogyFocusGateTool::NAME,
    TrilogySlaAuditTool::NAME,
    TrilogyTraceLineageTool::NAME,
    TrilogyOutboxControlTool::NAME,
];

/// Register all 12 Trilogy Federation tools onto a `rig_agent::AgentBuilder`.
pub fn register_trilogy_tools(
    builder: AgentBuilder,
    daemon: Arc<TrilogyFederationDaemon>,
) -> AgentBuilder {
    builder
        .tool(TrilogyStatusTool::new(daemon.clone()))
        .tool(TrilogyCompileInboxTool::new(daemon.clone()))
        .tool(TrilogyResolveConflictTool::new(daemon.clone()))
        .tool(TrilogyMeetingDossierTool::new(daemon.clone()))
        .tool(TrilogyApprovalActionTool::new(daemon.clone()))
        .tool(TrilogyDistributeNotesTool::new(daemon.clone()))
        .tool(TrilogyUnifiedBriefingTool::new(daemon.clone()))
        .tool(TrilogyReconcileDriftTool::new(daemon.clone()))
        .tool(TrilogyFocusGateTool::new(daemon.clone()))
        .tool(TrilogySlaAuditTool::new(daemon.clone()))
        .tool(TrilogyTraceLineageTool::new(daemon.clone()))
        .tool(TrilogyOutboxControlTool::new(daemon))
}

// ============================================================================
// Tool 1: `trilogy_federation_status`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyStatusArgs {
    /// When true, probe `/healthz` on `aumn-hub` and `aumn-cal` to refresh negotiated profiles.
    #[serde(default)]
    pub refresh_handshakes: bool,
}

#[derive(Clone)]
pub struct TrilogyStatusTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyStatusTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyStatusTool {
    const NAME: &'static str = "trilogy_federation_status";
    type Args = TrilogyStatusArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Inspect Trilogy federation health across aumn-agent, aumn-cal, and aumn-hub: circuit breakers, stream cursors, offline outbox depth, negotiated capabilities, and active DND gate.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let client = self.daemon.client();
        if args.refresh_handshakes {
            let trace = client.new_trace("tool_status_handshake", None);
            if client.config().hub.enabled {
                let _ = client.negotiate_peer(TrilogyServiceId::AumnHub, &trace).await;
            }
            if client.config().cal.enabled {
                let _ = client.negotiate_peer(TrilogyServiceId::AumnCal, &trace).await;
            }
        }
        let (transport, gate) = self.daemon.health_overview()?;
        let waiting_count = self.daemon.compiler().store().list_active_waiting_trackers()?.len();
        Ok(json!({
            "transport": transport,
            "dnd_gate": gate,
            "active_waiting_trackers": waiting_count,
            "registered_tools": TRILOGY_AGENT_TOOL_NAMES,
        }))
    }
}

// ============================================================================
// Tool 2: `trilogy_compile_inbox`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyCompileInboxArgs {
    /// Specific `aumn-hub` event IDs to compile, or omit to compile unread/filtered conversation messages.
    #[serde(default)]
    pub event_ids: Vec<i64>,
    #[serde(default)]
    pub source: Option<String>,
    #[serde(default)]
    pub conversation_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
    /// Preview extracted proposals, dedup clusters, and conflicts without mutating `aumn-cal`.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Clone)]
pub struct TrilogyCompileInboxTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyCompileInboxTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyCompileInboxTool {
    const NAME: &'static str = "trilogy_compile_inbox";
    type Args = TrilogyCompileInboxArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Compile inbound aumn-hub messages or conversation threads into deduplicated aumn-cal event proposals, deadline todos, waiting-on trackers, and conflict checks.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let out = self.execute(args).await?;
        Ok(out)
    }
}

impl TrilogyCompileInboxTool {
    async fn execute(&self, args: TrilogyCompileInboxArgs) -> Result<Value> {
        let client = self.daemon.client();
        let trace = client.new_trace("tool_compile_inbox", None);
        let mut events = Vec::new();
        if !args.event_ids.is_empty() {
            for id in args.event_ids {
                events.push(client.fetch_hub_event(id, false, &trace).await?);
            }
        } else {
            let page = client
                .fetch_hub_page(
                    None,
                    None,
                    args.source.as_deref(),
                    args.conversation_id.as_deref(),
                    None,
                    Some("mute"),
                    args.limit.unwrap_or(25).clamp(1, 100),
                    &trace,
                )
                .await?;
            events = page.events;
        }

        let report = if args.dry_run {
            let mut cfg = self.daemon.compiler().config().clone();
            cfg.dry_run = true;
            let preview_compiler = HubToCalCompiler::new(
                cfg,
                client.clone(),
                self.daemon.compiler().store().clone(),
            );
            preview_compiler.compile_batch(events, &trace).await?
        } else {
            self.daemon.compiler().compile_batch(events, &trace).await?
        };
        Ok(serde_json::to_value(report)?)
    }
}

// ============================================================================
// Tool 3: `trilogy_resolve_conflict`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyResolveConflictArgs {
    /// Existing `aumn-cal` `event_id` to inspect for overlaps, or omit to evaluate an ad-hoc window.
    #[serde(default)]
    pub event_id: Option<String>,
    /// Start timestamp (`RFC3339`, `YYYY-MM-DD HH:MM`, or epoch ms) when evaluating an ad-hoc window.
    #[serde(default)]
    pub start_at: Option<String>,
    /// Duration in minutes (default: `45`) when `event_id` is omitted.
    #[serde(default)]
    pub duration_mins: Option<i64>,
    /// Issue an interactive Telegram/Slack/Feishu approval card when conflicts are found.
    #[serde(default)]
    pub issue_approval_card: bool,
    #[serde(default)]
    pub chat_routing_key: Option<String>,
}

#[derive(Clone)]
pub struct TrilogyResolveConflictTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyResolveConflictTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyResolveConflictTool {
    const NAME: &'static str = "trilogy_resolve_conflict";
    type Args = TrilogyResolveConflictArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Analyze aumn-cal schedule conflicts, buffer squeezes, and holiday rules for an event or candidate time window, returning ranked free-slot alternatives and optional approval cards.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let out = self.execute(args).await?;
        Ok(out)
    }
}

impl TrilogyResolveConflictTool {
    async fn execute(&self, args: TrilogyResolveConflictArgs) -> Result<Value> {
        let client = self.daemon.client();
        let trace = client.new_trace("tool_resolve_conflict", None);
        let tz = &self.daemon.compiler().config().timezone;
        let now = now_ms();

        if let Some(eid) = args.event_id.as_deref() {
            if args.issue_approval_card {
                if let Some((rep, sess, card)) = self
                    .daemon
                    .lifecycle()
                    .check_and_issue_conflict_card(eid, args.chat_routing_key.as_deref(), now, &trace)
                    .await?
                {
                    return Ok(json!({ "conflict": rep, "negotiation_session": sess, "approval_card": card }));
                }
            }
            let ev = client.get_cal_event(eid, &trace).await?;
            let horizon = client
                .list_cal_events(
                    ev.start_at_ms - 6 * 3_600_000,
                    ev.end_at_ms + 72 * 3_600_000,
                    Some(&["confirmed", "tentative"]),
                    &trace,
                )
                .await?;
            let rep = self.daemon.compiler().conflict_analyzer().analyze(
                ev.start_at_ms,
                ev.end_at_ms,
                ev.all_day,
                ev.location.as_deref(),
                Some(&ev.id),
                &ev.timezone,
                &horizon,
                &[],
                None,
            );
            return Ok(json!({ "conflict": rep }));
        }

        let start_raw = args
            .start_at
            .as_deref()
            .context("supply either `event_id` or `start_at`")?;
        let start_ms = parse_flexible_time_ms(start_raw, tz)?;
        let end_ms = start_ms + args.duration_mins.unwrap_or(45).clamp(15, 480) * 60_000;
        let horizon = client
            .list_cal_events(
                start_ms - 6 * 3_600_000,
                end_ms + 72 * 3_600_000,
                Some(&["confirmed", "tentative"]),
                &trace,
            )
            .await?;
        let rep = self.daemon.compiler().conflict_analyzer().analyze(
            start_ms, end_ms, false, None, None, tz, &horizon, &[], None,
        );
        Ok(json!({ "conflict": rep }))
    }
}

// ============================================================================
// Tool 4: `trilogy_meeting_dossier`
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyMeetingDossierArgs {
    /// Target `aumn-cal` `event_id` to synthesize a pre-meeting executive dossier and readiness audit for.
    pub event_id: String,
    /// Optionally book the suggested `[Prep]` focus block in `aumn-cal` if readiness gaps exist.
    #[serde(default)]
    pub book_suggested_prep_block: bool,
}

#[derive(Clone)]
pub struct TrilogyMeetingDossierTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyMeetingDossierTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyMeetingDossierTool {
    const NAME: &'static str = "trilogy_meeting_dossier";
    type Args = TrilogyMeetingDossierArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Synthesize a T-30m pre-meeting executive dossier and readiness audit for an aumn-cal event, combining aumn-hub attendee open threads, linked CalGoals, open CalTodos, and waiting-on trackers.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let out = self.execute(args).await?;
        Ok(out)
    }
}

impl TrilogyMeetingDossierTool {
    async fn execute(&self, args: TrilogyMeetingDossierArgs) -> Result<Value> {
        let client = self.daemon.client();
        let trace = client.new_trace(
            "tool_meeting_dossier",
            Some(TrilogyEntityUri::cal_event(&args.event_id)),
        );
        let (dossier, audit) = self
            .daemon
            .lifecycle()
            .synthesize_dossier_for_event_id(&args.event_id, now_ms(), &trace)
            .await?;

        let mut booked_prep_id: Option<String> = None;
        if args.book_suggested_prep_block
            && let Some(ref prep) = audit.suggested_prep_block
        {
            let req = prep.to_direct_calendar_request(
                &args.event_id,
                &self.daemon.compiler().config().timezone,
            );
            if let Some(created) = client
                .create_direct_cal_event_resilient(
                    &req,
                    Some(format!("tool_prep:{}", args.event_id)),
                    &trace,
                )
                .await?
                .into_live()
            {
                booked_prep_id = Some(created.id);
            }
        }
        Ok(json!({
            "dossier": dossier,
            "readiness_audit": audit,
            "booked_prep_event_id": booked_prep_id,
        }))
    }
}

// ============================================================================
// Tool 5: `trilogy_approval_action`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyApprovalActionArgs {
    /// Mode: `"button_callback"` (pass `callback_data`) or `"text_reply"` (pass `chat_routing_key` + `reply_text`).
    pub mode: String,
    #[serde(default)]
    pub callback_data: Option<String>,
    #[serde(default)]
    pub chat_routing_key: Option<String>,
    #[serde(default)]
    pub reply_text: Option<String>,
}

#[derive(Clone)]
pub struct TrilogyApprovalActionTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyApprovalActionTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyApprovalActionTool {
    const NAME: &'static str = "trilogy_approval_action";
    type Args = TrilogyApprovalActionArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Execute an interactive Telegram/Slack/Feishu approval button callback (`trg:...`) or plain-text quick-reply to confirm, reschedule, decline, or snooze a meeting proposal across aumn-cal and aumn-hub.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let out = self.execute(args).await?;
        Ok(out)
    }
}

impl TrilogyApprovalActionTool {
    async fn execute(&self, args: TrilogyApprovalActionArgs) -> Result<Value> {
        let trace = self.daemon.client().new_trace("tool_approval_action", None);
        let now = now_ms();
        let outcome = match args.mode.trim() {
            "button_callback" => {
                let cb = args
                    .callback_data
                    .as_deref()
                    .context("`callback_data` required for mode=button_callback")?;
                self.daemon
                    .lifecycle()
                    .handle_button_callback(cb, now, &trace)
                    .await?
            }
            "text_reply" => {
                let key = args
                    .chat_routing_key
                    .as_deref()
                    .context("`chat_routing_key` required for mode=text_reply")?;
                let txt = args
                    .reply_text
                    .as_deref()
                    .context("`reply_text` required for mode=text_reply")?;
                self.daemon
                    .lifecycle()
                    .handle_text_approval_reply(key, txt, now, &trace)
                    .await?
            }
            other => bail!("unsupported mode `{other}`; use `button_callback` or `text_reply`"),
        };
        Ok(serde_json::to_value(outcome)?)
    }
}

// ============================================================================
// Tool 6: `trilogy_distribute_meeting_notes`
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyDistributeNotesArgs {
    /// Completed `aumn-cal` `event_id` that the meeting notes belong to.
    pub event_id: String,
    /// Markdown or plain-text post-meeting notes / transcript recap containing decisions and action items.
    pub notes_markdown: String,
    /// Optional `aumn-hub` `conversation_id` to post the closed-loop recap follow-up marker to.
    #[serde(default)]
    pub hub_conversation_id: Option<String>,
}

#[derive(Clone)]
pub struct TrilogyDistributeNotesTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyDistributeNotesTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyDistributeNotesTool {
    const NAME: &'static str = "trilogy_distribute_meeting_notes";
    type Args = TrilogyDistributeNotesArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Parse post-meeting notes into decisions and action items, distributing self-owned todos to aumn-cal, peer-owned deliverables to waiting-on trackers, and recap follow-up markers back to aumn-hub.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let trace = self.daemon.client().new_trace(
            "tool_distribute_notes",
            Some(TrilogyEntityUri::cal_event(&args.event_id)),
        );
        let rep = self
            .daemon
            .lifecycle()
            .process_post_meeting_notes(
                &args.event_id,
                &args.notes_markdown,
                args.hub_conversation_id.as_deref(),
                &trace,
            )
            .await?;
        serde_json::to_value(rep).map_err(|e| AgentToolError(e.to_string()))
    }
}

// ============================================================================
// Tool 7: `trilogy_unified_briefing`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyUnifiedBriefingArgs {
    /// Edition: `"morning"` or `"evening"` (defaults to `"morning"`).
    #[serde(default)]
    pub edition: Option<String>,
    /// Optional civil date override (`YYYY-MM-DD`).
    #[serde(default)]
    pub date: Option<String>,
}

#[derive(Clone)]
pub struct TrilogyUnifiedBriefingTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyUnifiedBriefingTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyUnifiedBriefingTool {
    const NAME: &'static str = "trilogy_unified_briefing";
    type Args = TrilogyUnifiedBriefingArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Compile a 3-service Unified Trilogy Morning or Evening Executive Briefing synthesizing aumn-cal schedule/focus/goals/todos, aumn-hub VIP unread backlog, and aumn-agent SLA & DND status.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let edition = match args.edition.as_deref().map(str::trim) {
            Some("evening" | "Evening") => TrilogyBriefingEdition::Evening,
            _ => TrilogyBriefingEdition::Morning,
        };
        let trace = self.daemon.client().new_trace("tool_unified_briefing", None);
        let briefing = self
            .daemon
            .compile_unified_briefing(edition, args.date.as_deref(), now_ms(), &trace)
            .await?;
        serde_json::to_value(briefing).map_err(|e| AgentToolError(e.to_string()))
    }
}

// ============================================================================
// Tool 8: `trilogy_reconcile_drift`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyReconcileDriftArgs {
    /// When true, detect anomalies and preview planned repairs without writing changes.
    #[serde(default)]
    pub dry_run: bool,
}

#[derive(Clone)]
pub struct TrilogyReconcileDriftTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyReconcileDriftTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyReconcileDriftTool {
    const NAME: &'static str = "trilogy_reconcile_drift";
    type Args = TrilogyReconcileDriftArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Run 3-way cross-repository drift detection and state healing across agent.db, aumn-cal, and aumn-hub (`dry_run: true` for preview, `false` to heal).".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let trace = self.daemon.client().new_trace("tool_reconcile_drift", None);
        let (audit, execution) = self
            .daemon
            .run_reconciliation(args.dry_run, now_ms(), &trace)
            .await?;
        Ok(json!({ "drift_audit": audit, "reconciliation": execution }))
    }
}

// ============================================================================
// Tool 9: `trilogy_focus_gate`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyFocusGateArgs {
    /// Operation: `"status"`, `"sync"`, `"override_focus"`, `"override_open"`, or `"clear_override"`.
    pub op: String,
    /// Override duration in minutes (`1..=1440`, default `60`).
    #[serde(default)]
    pub duration_mins: Option<u32>,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Clone)]
pub struct TrilogyFocusGateTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyFocusGateTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyFocusGateTool {
    const NAME: &'static str = "trilogy_focus_gate";
    type Args = TrilogyFocusGateArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Inspect, sync, or override smart Focus-Block & DND notification gating between aumn-cal, aumn-agent, and aumn-hub conversation policy leases.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let out = self.execute(args).await?;
        Ok(out)
    }
}

impl TrilogyFocusGateTool {
    async fn execute(&self, args: TrilogyFocusGateArgs) -> Result<Value> {
        let now = now_ms();
        let mins = args.duration_mins.unwrap_or(60);
        let reason = args.reason.as_deref().unwrap_or("operator tool override");
        let status = match args.op.trim() {
            "status" => self.daemon.focus_dnd().current_status(),
            "sync" => {
                let trace = self.daemon.client().new_trace("tool_focus_sync", None);
                let world = self.daemon.capture_world_snapshot(now, &trace).await?;
                self.daemon
                    .focus_dnd()
                    .sync_with_services(&world.cal_events, &world.hub_conversations, now, &trace)
                    .await?
            }
            "override_focus" => self.daemon.focus_dnd().set_manual_override(
                Some(NotificationGateMode::ManualDndOverride),
                mins,
                reason,
                now,
            ),
            "override_open" => self.daemon.focus_dnd().set_manual_override(
                Some(NotificationGateMode::Open),
                mins,
                reason,
                now,
            ),
            "clear_override" => self.daemon.focus_dnd().set_manual_override(None, mins, reason, now),
            other => bail!("unknown op `{other}`"),
        };
        Ok(serde_json::to_value(status)?)
    }
}

// ============================================================================
// Tool 10: `trilogy_sla_audit`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogySlaAuditArgs {
    /// Optional domain filter (`"vip_inbox_response"`, `"high_priority_cal_todo"`, `"waiting_on_counterparty"`, `"unconfirmed_imminent_meeting"`).
    #[serde(default)]
    pub domain: Option<String>,
}

#[derive(Clone)]
pub struct TrilogySlaAuditTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogySlaAuditTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogySlaAuditTool {
    const NAME: &'static str = "trilogy_sla_audit";
    type Args = TrilogySlaAuditArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Audit approaching or breached SLAs across VIP aumn-hub threads, overdue P0/P1 aumn-cal todos, waiting-on counterparty commitments, and unconfirmed imminent meetings.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let now = now_ms();
        let trace = self.daemon.client().new_trace("tool_sla_audit", None);
        let world = self.daemon.capture_world_snapshot(now, &trace).await?;
        let hub_recent = if self.daemon.client().config().hub.enabled {
            self.daemon
                .client()
                .fetch_hub_page(None, None, None, None, None, Some("mute"), 50, &trace)
                .await
                .map(|p| p.events)
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut rep = self.daemon.sla_engine().audit_all(
            &hub_recent,
            &world.cal_events,
            &world.cal_todos,
            &world.agent_waiting_trackers,
            now,
            &trace,
        )?;
        if let Some(dom) = args.domain.as_deref().filter(|s| !s.trim().is_empty()) {
            rep.findings.retain(|f| f.domain.as_str() == dom.trim());
        }
        serde_json::to_value(rep).map_err(|e| AgentToolError(e.to_string()))
    }
}

// ============================================================================
// Tool 11: `trilogy_trace_lineage`
// ============================================================================

#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyTraceLineageArgs {
    /// Trilogy entity URI (e.g. `"aumn-hub:1024"`, `"event:evt_42"`, `"todo:td_9"`, `"tracking:trk_1"`).
    pub entity_uri: String,
    /// Maximum BFS traversal depth (`1..=8`, default `4`).
    #[serde(default)]
    pub max_depth: Option<usize>,
}

#[derive(Clone)]
pub struct TrilogyTraceLineageTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyTraceLineageTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyTraceLineageTool {
    const NAME: &'static str = "trilogy_trace_lineage";
    type Args = TrilogyTraceLineageArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Inspect the causal provenance DAG linking an aumn-hub message, aumn-cal event/todo, and aumn-agent tracking item across the Trilogy federation.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let uri: TrilogyEntityUri = args
            .entity_uri
            .parse()
            .map_err(AgentToolError::from)?;
        let graph = self
            .daemon
            .client()
            .lineage()
            .inspect_lineage(&uri, args.max_depth.unwrap_or(4));
        Ok(serde_json::to_value(graph).map_err(|e| AgentToolError::from(anyhow::Error::from(e)))?)
    }
}

// ============================================================================
// Tool 12: `trilogy_outbox_control`
// ============================================================================

#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
pub struct TrilogyOutboxControlArgs {
    /// Operation: `"summary"`, `"list_pending"`, `"list_dead_letters"`, `"flush_now"`, `"requeue_dead_letters"`, or `"purge_delivered"`.
    pub op: String,
    #[serde(default)]
    pub outbox_id: Option<String>,
    #[serde(default)]
    pub limit: Option<usize>,
}

#[derive(Clone)]
pub struct TrilogyOutboxControlTool {
    daemon: Arc<TrilogyFederationDaemon>,
}

impl TrilogyOutboxControlTool {
    pub fn new(daemon: Arc<TrilogyFederationDaemon>) -> Self {
        Self { daemon }
    }
}

impl Tool for TrilogyOutboxControlTool {
    const NAME: &'static str = "trilogy_outbox_control";
    type Args = TrilogyOutboxControlArgs;
    type Output = Value;
    type Error = AgentToolError;

    fn description(&self) -> String {
        "Inspect, flush, requeue dead-lettered mutations, or purge delivered receipts in the durable Trilogy offline outbox queue.".into()
    }

    fn parameters(&self) -> Value {
        args_schema::<Self::Args>()
    }

    async fn call(&self, _ctx: &mut ToolContext, args: Self::Args) -> std::result::Result<Value, AgentToolError> {
        let out = self.execute(args).await?;
        Ok(out)
    }
}

impl TrilogyOutboxControlTool {
    async fn execute(&self, args: TrilogyOutboxControlArgs) -> Result<Value> {
        let client = self.daemon.client();
        let outbox = client.outbox();
        let lim = args.limit.unwrap_or(25).clamp(1, 100);
        let now = now_ms();

        match args.op.trim() {
            "summary" => Ok(serde_json::to_value(outbox.summary()?)?),
            "list_pending" => Ok(json!({ "items": outbox.list_by_status(OutboxEntryStatus::Pending, lim)? })),
            "list_dead_letters" => Ok(json!({ "items": outbox.list_by_status(OutboxEntryStatus::DeadLetter, lim)? })),
            "flush_now" => Ok(serde_json::to_value(client.flush_outbox_once("tool_flush", lim).await?)?),
            "requeue_dead_letters" => {
                let count = outbox.requeue_dead_letters(args.outbox_id.as_deref(), None, now)?;
                Ok(json!({ "requeued_count": count }))
            }
            "purge_delivered" => {
                let purged = outbox.purge_delivered_before(now.saturating_add(1))?;
                Ok(json!({ "purged_count": purged }))
            }
            other => bail!("unsupported outbox op `{other}`"),
        }
    }
}
