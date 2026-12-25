use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use uuid::Uuid;

use crate::workflow_graph::checkpoint_store::CheckpointRecord;
use crate::workflow_graph::durable_runner::DurableWorkflowRunner;
use crate::workflow_graph::error::{ExecutionError, WorkflowError, WorkflowResult};
use crate::workflow_graph::event_journal::JournalEventPayload;
use crate::workflow_graph::pregel::{ExecutionConfig, PendingInterrupt, WorkflowExecutionReport};
use crate::workflow_graph::registry::{
    NodeExecutionOutput, NodeExecutionRequest, RawNodeHandler, RoutingDirective,
};
use crate::workflow_graph::state_store::GraphStateView;
use crate::workflow_graph::types::{
    NodeId, RunId, RunStatus, StatePatch, SuperstepIndex, TypedState, WorkflowId, current_epoch_ms,
};

/// Operational urgency / risk level of a human-in-the-loop approval breakpoint.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum InterruptSeverity {
    Low,
    #[default]
    Medium,
    High,
    Critical,
}

/// Lifecycle state of an approval ticket inside the human-in-the-loop inbox.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ApprovalTicketStatus {
    Pending,
    Approved,
    EditedAndApproved,
    Rejected,
    Escalated,
    Expired,
}

impl ApprovalTicketStatus {
    pub fn is_open(self) -> bool {
        matches!(self, Self::Pending | Self::Escalated)
    }
}

/// Individual reviewer signoff vote recorded toward single- or multi-approver quorum gates.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewerVote {
    pub reviewer_id: String,
    pub approved: bool,
    pub comment: Option<String>,
    pub state_overrides: StatePatch,
    pub redirect_frontier: Option<Vec<NodeId>>,
    pub voted_at_ms: u64,
}

/// Persisted human-in-the-loop approval ticket awaiting review or resolved.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ApprovalTicket {
    pub interrupt_id: String,
    pub workflow_id: WorkflowId,
    pub run_id: RunId,
    pub thread_id: String,
    pub node_id: NodeId,
    pub superstep: SuperstepIndex,
    pub severity: InterruptSeverity,
    pub required_quorum: usize,
    pub prompt: String,
    pub payload: Value,
    pub status: ApprovalTicketStatus,
    pub votes: Vec<ReviewerVote>,
    pub escalation_queue: Option<String>,
    pub created_at_ms: u64,
    pub expires_at_ms: Option<u64>,
    pub resolved_at_ms: Option<u64>,
}

impl ApprovalTicket {
    pub fn from_pending_interrupt(
        workflow_id: WorkflowId,
        run_id: RunId,
        thread_id: impl Into<String>,
        interrupt: &PendingInterrupt,
        severity: InterruptSeverity,
        required_quorum: usize,
        ttl_ms: Option<u64>,
    ) -> Self {
        let now = current_epoch_ms();
        Self {
            interrupt_id: interrupt.interrupt_id.clone(),
            workflow_id,
            run_id,
            thread_id: thread_id.into(),
            node_id: interrupt.node_id.clone(),
            superstep: interrupt.superstep,
            severity,
            required_quorum: required_quorum.max(1),
            prompt: interrupt.prompt.clone(),
            payload: interrupt.payload.clone(),
            status: ApprovalTicketStatus::Pending,
            votes: Vec::new(),
            escalation_queue: None,
            created_at_ms: now,
            expires_at_ms: ttl_ms.map(|ttl| now.saturating_add(ttl)),
            resolved_at_ms: None,
        }
    }

    pub fn approval_count(&self) -> usize {
        self.votes.iter().filter(|v| v.approved).count()
    }

    pub fn has_reached_quorum(&self) -> bool {
        self.approval_count() >= self.required_quorum
    }
}

/// Decision action submitted by a human operator or external governance service.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "decision", rename_all = "snake_case")]
pub enum HumanApprovalDecision {
    /// Approve and resume execution along the normal outgoing frontier.
    Approve {
        reviewer_id: String,
        comment: Option<String>,
    },
    /// Approve while modifying state channels and optionally redirecting the active frontier.
    EditAndResume {
        reviewer_id: String,
        comment: Option<String>,
        state_overrides: StatePatch,
        redirect_frontier: Option<Vec<NodeId>>,
    },
    /// Reject the action, terminating the workflow run as `Cancelled`.
    Reject {
        reviewer_id: String,
        reason: String,
    },
    /// Keep the run paused while escalating the approval ticket to a senior review queue.
    Escalate {
        reviewer_id: String,
        target_queue: String,
        note: String,
    },
}

/// Declarative breakpoint predicate evaluated by `BreakpointGateNode` wrappers.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum BreakpointCondition {
    /// Pause unconditionally whenever this node finishes (post-execution review) or before executing.
    Always { prompt: String },
    /// Pause only when `channel` equals `expected_value`.
    WhenChannelEquals {
        channel: String,
        expected_value: Value,
        prompt: String,
    },
    /// Pause when numeric `channel` exceeds `threshold` (e.g., transfer amount > $500 or risk > 0.8).
    WhenNumericChannelExceeds {
        channel: String,
        threshold: f64,
        prompt: String,
    },
}

impl BreakpointCondition {
    pub fn evaluate(&self, view: &GraphStateView) -> Option<(String, Value)> {
        match self {
            Self::Always { prompt } => Some((prompt.clone(), Value::Null)),
            Self::WhenChannelEquals {
                channel,
                expected_value,
                prompt,
            } => {
                let actual = view.get_raw(channel)?;
                if actual == expected_value {
                    Some((
                        prompt.clone(),
                        serde_json::json!({"channel": channel, "matched": actual}),
                    ))
                } else {
                    None
                }
            }
            Self::WhenNumericChannelExceeds {
                channel,
                threshold,
                prompt,
            } => {
                let actual = view.get_raw(channel)?.as_f64()?;
                if actual > *threshold {
                    Some((
                        prompt.clone(),
                        serde_json::json!({
                            "channel": channel,
                            "value": actual,
                            "threshold": threshold,
                        }),
                    ))
                } else {
                    None
                }
            }
        }
    }
}

/// Non-invasive node decorator wrapping any `RawNodeHandler` with post-execution
/// declarative `BreakpointCondition` evaluation. If the condition triggers after the
/// inner handler produces its `StatePatch`, the output's directive is upgraded to
/// `RoutingDirective::RequestInterrupt` with a unique `interrupt_id`!
pub struct BreakpointWrappedNode {
    inner: Arc<dyn RawNodeHandler>,
    condition: BreakpointCondition,
}

impl BreakpointWrappedNode {
    pub fn new(inner: Arc<dyn RawNodeHandler>, condition: BreakpointCondition) -> Self {
        Self { inner, condition }
    }
}

#[async_trait]
impl RawNodeHandler for BreakpointWrappedNode {
    async fn execute(&self, request: NodeExecutionRequest) -> WorkflowResult<NodeExecutionOutput> {
        let mut output = self.inner.execute(request.clone()).await?;
        if matches!(output.directive, RoutingDirective::FollowGraphEdges) {
            // Merge the node's own outgoing patch into a preview state map so post-conditions see fresh outputs.
            let mut preview = request.state_view.raw_channels().clone();
            for (k, v) in &output.patch.updates {
                preview.insert(k.clone(), v.clone());
            }
            let preview_view = GraphStateView::new(
                request.state_view.version().next(),
                request.superstep,
                preview,
                request.state_view.ready_barriers().clone(),
            );
            if let Some((prompt, meta_payload)) = self.condition.evaluate(&preview_view) {
                let intr_id = format!("intr_{}_{}", request.node_id, Uuid::now_v7().simple());
                output.directive = RoutingDirective::RequestInterrupt {
                    interrupt_id: intr_id,
                    prompt,
                    payload: meta_payload,
                };
            }
        }
        Ok(output)
    }
}

/// Persistence store for human-in-the-loop approval tickets.
pub trait ApprovalInboxStore: Send + Sync {
    fn upsert_ticket(&self, ticket: &ApprovalTicket) -> WorkflowResult<()>;
    fn get_ticket(&self, interrupt_id: &str) -> WorkflowResult<Option<ApprovalTicket>>;
    fn list_open_tickets(&self, queue_filter: Option<&str>) -> WorkflowResult<Vec<ApprovalTicket>>;
    fn list_for_run(&self, run_id: &RunId) -> WorkflowResult<Vec<ApprovalTicket>>;
    fn expire_overdue_tickets(&self, now_ms: u64) -> WorkflowResult<usize>;
}

const APPROVAL_SCHEMA_SQL: &str = r#"
CREATE TABLE IF NOT EXISTS wf_approval_inbox (
    interrupt_id   TEXT PRIMARY KEY,
    run_id         TEXT NOT NULL,
    thread_id      TEXT NOT NULL,
    status         TEXT NOT NULL,
    expires_at_ms  INTEGER,
    ticket_json    TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_wf_approval_run
    ON wf_approval_inbox (run_id);

CREATE INDEX IF NOT EXISTS idx_wf_approval_status
    ON wf_approval_inbox (status, expires_at_ms);
"#;

/// Durable SQLite-backed human-in-the-loop approval inbox store.
#[derive(Clone)]
pub struct SqliteApprovalInboxStore {
    conn: Arc<Mutex<Connection>>,
}

impl SqliteApprovalInboxStore {
    pub fn open_path(path: impl AsRef<Path>) -> WorkflowResult<Self> {
        let conn = Connection::open(path.as_ref())
            .map_err(|e| WorkflowError::persistence(format!("approval sqlite open failed: {e}")))?;
        Self::from_connection(conn)
    }

    pub fn open_in_memory() -> WorkflowResult<Self> {
        let conn = Connection::open_in_memory()
            .map_err(|e| WorkflowError::persistence(format!("approval in-memory failed: {e}")))?;
        Self::from_connection(conn)
    }

    pub fn from_connection(conn: Connection) -> WorkflowResult<Self> {
        conn.execute_batch(
            "PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON;",
        )
        .map_err(|e| WorkflowError::persistence(format!("approval pragma failed: {e}")))?;
        conn.execute_batch(APPROVAL_SCHEMA_SQL)
            .map_err(|e| WorkflowError::persistence(format!("approval schema failed: {e}")))?;
        Ok(Self {
            conn: Arc::new(Mutex::new(conn)),
        })
    }

    fn lock_conn(&self) -> WorkflowResult<std::sync::MutexGuard<'_, Connection>> {
        self.conn
            .lock()
            .map_err(|_| WorkflowError::persistence("sqlite approval mutex poisoned"))
    }
}

impl ApprovalInboxStore for SqliteApprovalInboxStore {
    fn upsert_ticket(&self, ticket: &ApprovalTicket) -> WorkflowResult<()> {
        let status_str = serde_json::to_string(&ticket.status)?;
        let ticket_json = serde_json::to_string(ticket)?;
        let exp_i64 = ticket
            .expires_at_ms
            .map(|ms| i64::try_from(ms).unwrap_or(i64::MAX));
        let conn = self.lock_conn()?;
        conn.execute(
            r#"
            INSERT OR REPLACE INTO wf_approval_inbox (
                interrupt_id, run_id, thread_id, status, expires_at_ms, ticket_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            "#,
            params![
                ticket.interrupt_id,
                ticket.run_id.as_str(),
                ticket.thread_id,
                status_str,
                exp_i64,
                ticket_json,
            ],
        )
        .map_err(|e| WorkflowError::persistence(format!("approval upsert failed: {e}")))?;
        Ok(())
    }

    fn get_ticket(&self, interrupt_id: &str) -> WorkflowResult<Option<ApprovalTicket>> {
        let conn = self.lock_conn()?;
        let raw_opt: Option<String> = conn
            .query_row(
                "SELECT ticket_json FROM wf_approval_inbox WHERE interrupt_id = ?1",
                params![interrupt_id],
                |row| row.get(0),
            )
            .optional()
            .map_err(|e| WorkflowError::persistence(format!("approval get failed: {e}")))?;
        match raw_opt {
            Some(json) => Ok(Some(serde_json::from_str(&json)?)),
            None => Ok(None),
        }
    }

    fn list_open_tickets(&self, queue_filter: Option<&str>) -> WorkflowResult<Vec<ApprovalTicket>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare("SELECT ticket_json FROM wf_approval_inbox ORDER BY rowid ASC")
            .map_err(|e| WorkflowError::persistence(format!("approval list failed: {e}")))?;
        let rows = stmt
            .query_map([], |row| row.get::<_, String>(0))
            .map_err(|e| WorkflowError::persistence(format!("approval query failed: {e}")))?;

        let mut out = Vec::new();
        for item in rows {
            let json = item
                .map_err(|e| WorkflowError::persistence(format!("approval row failed: {e}")))?;
            let ticket: ApprovalTicket = serde_json::from_str(&json)?;
            if !ticket.status.is_open() {
                continue;
            }
            if let Some(q) = queue_filter
                && ticket.escalation_queue.as_deref() != Some(q)
            {
                continue;
            }
            out.push(ticket);
        }
        Ok(out)
    }

    fn list_for_run(&self, run_id: &RunId) -> WorkflowResult<Vec<ApprovalTicket>> {
        let conn = self.lock_conn()?;
        let mut stmt = conn
            .prepare(
                "SELECT ticket_json FROM wf_approval_inbox WHERE run_id = ?1 ORDER BY rowid ASC",
            )
            .map_err(|e| WorkflowError::persistence(format!("list_for_run failed: {e}")))?;
        let rows = stmt
            .query_map(params![run_id.as_str()], |row| row.get::<_, String>(0))
            .map_err(|e| WorkflowError::persistence(format!("list_for_run query failed: {e}")))?;

        let mut out = Vec::new();
        for item in rows {
            let json = item
                .map_err(|e| WorkflowError::persistence(format!("approval row failed: {e}")))?;
            out.push(serde_json::from_str(&json)?);
        }
        Ok(out)
    }

    fn expire_overdue_tickets(&self, now_ms: u64) -> WorkflowResult<usize> {
        let open = self.list_open_tickets(None)?;
        let mut expired = 0usize;
        for mut ticket in open {
            if let Some(deadline) = ticket.expires_at_ms
                && now_ms >= deadline
            {
                ticket.status = ApprovalTicketStatus::Expired;
                ticket.resolved_at_ms = Some(now_ms);
                self.upsert_ticket(&ticket)?;
                expired += 1;
            }
        }
        Ok(expired)
    }
}

/// Thread-safe in-memory `ApprovalInboxStore`.
#[derive(Debug, Clone, Default)]
pub struct InMemoryApprovalInboxStore {
    tickets: Arc<Mutex<BTreeMap<String, ApprovalTicket>>>,
}

impl InMemoryApprovalInboxStore {
    pub fn new() -> Self {
        Self::default()
    }
}

impl ApprovalInboxStore for InMemoryApprovalInboxStore {
    fn upsert_ticket(&self, ticket: &ApprovalTicket) -> WorkflowResult<()> {
        let mut guard = self
            .tickets
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory approval mutex poisoned"))?;
        guard.insert(ticket.interrupt_id.clone(), ticket.clone());
        Ok(())
    }

    fn get_ticket(&self, interrupt_id: &str) -> WorkflowResult<Option<ApprovalTicket>> {
        let guard = self
            .tickets
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory approval mutex poisoned"))?;
        Ok(guard.get(interrupt_id).cloned())
    }

    fn list_open_tickets(&self, queue_filter: Option<&str>) -> WorkflowResult<Vec<ApprovalTicket>> {
        let guard = self
            .tickets
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory approval mutex poisoned"))?;
        Ok(guard
            .values()
            .filter(|t| {
                t.status.is_open()
                    && queue_filter.is_none_or(|q| t.escalation_queue.as_deref() == Some(q))
            })
            .cloned()
            .collect())
    }

    fn list_for_run(&self, run_id: &RunId) -> WorkflowResult<Vec<ApprovalTicket>> {
        let guard = self
            .tickets
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory approval mutex poisoned"))?;
        Ok(guard
            .values()
            .filter(|t| &t.run_id == run_id)
            .cloned()
            .collect())
    }

    fn expire_overdue_tickets(&self, now_ms: u64) -> WorkflowResult<usize> {
        let mut guard = self
            .tickets
            .lock()
            .map_err(|_| WorkflowError::persistence("in-memory approval mutex poisoned"))?;
        let mut count = 0;
        for ticket in guard.values_mut() {
            if ticket.status.is_open()
                && let Some(exp) = ticket.expires_at_ms
                && now_ms >= exp
            {
                ticket.status = ApprovalTicketStatus::Expired;
                ticket.resolved_at_ms = Some(now_ms);
                count += 1;
            }
        }
        Ok(count)
    }
}

/// Result returned when applying a human decision to an interrupted workflow run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case")]
pub enum InterruptResolutionOutcome<S> {
    /// Multi-approver quorum not yet satisfied or ticket escalated; run remains paused.
    AwaitingAdditionalQuorum { ticket: ApprovalTicket },
    /// Reviewer rejected the operation; run marked `Cancelled` in checkpoint & journal.
    RejectedAndCancelled { ticket: ApprovalTicket },
    /// Quorum reached; state overrides applied and workflow resumed to completion (or next interrupt).
    Resumed {
        ticket: ApprovalTicket,
        report: WorkflowExecutionReport<S>,
    },
}

/// High-level coordinator connecting `DurableWorkflowRunner<S>` with an `ApprovalInboxStore`
/// for end-to-end human-in-the-loop `Interrupt` registration, quorum voting, payload editing,
/// and durable resumption.
pub struct HumanInTheLoopController<S: TypedState = Value> {
    runner: Arc<DurableWorkflowRunner<S>>,
    inbox: Arc<dyn ApprovalInboxStore>,
    default_severity: InterruptSeverity,
    default_quorum: usize,
    default_ttl_ms: Option<u64>,
}

impl<S: TypedState> HumanInTheLoopController<S> {
    pub fn new(
        runner: Arc<DurableWorkflowRunner<S>>,
        inbox: Arc<dyn ApprovalInboxStore>,
    ) -> Self {
        Self {
            runner,
            inbox,
            default_severity: InterruptSeverity::Medium,
            default_quorum: 1,
            default_ttl_ms: None,
        }
    }

    pub fn with_quorum(mut self, required_quorum: usize) -> Self {
        self.default_quorum = required_quorum.max(1);
        self
    }

    pub fn with_severity(mut self, severity: InterruptSeverity) -> Self {
        self.default_severity = severity;
        self
    }

    pub fn with_ttl_ms(mut self, ttl_ms: u64) -> Self {
        self.default_ttl_ms = Some(ttl_ms);
        self
    }

    pub fn inbox(&self) -> &Arc<dyn ApprovalInboxStore> {
        &self.inbox
    }

    /// Runs a durable workflow and automatically registers an `ApprovalTicket` in `inbox`
    /// whenever execution pauses at an interrupt breakpoint.
    pub async fn start_managed_run(
        &self,
        thread_id: impl Into<String>,
        initial_state: S,
        config: ExecutionConfig,
    ) -> WorkflowResult<(WorkflowExecutionReport<S>, Option<ApprovalTicket>)> {
        let thread = thread_id.into();
        let report = self.runner.start_run(&thread, initial_state, config).await?;
        let ticket = self.register_if_interrupted(&thread, &report)?;
        Ok((report, ticket))
    }

    fn register_if_interrupted(
        &self,
        thread_id: &str,
        report: &WorkflowExecutionReport<S>,
    ) -> WorkflowResult<Option<ApprovalTicket>> {
        if report.status == RunStatus::Interrupted
            && let Some(intr) = &report.checkpoint.pending_interrupt
        {
            let ticket = ApprovalTicket::from_pending_interrupt(
                report.workflow_id.clone(),
                report.run_id.clone(),
                thread_id,
                intr,
                self.default_severity,
                self.default_quorum,
                self.default_ttl_ms,
            );
            self.inbox.upsert_ticket(&ticket)?;
            return Ok(Some(ticket));
        }
        Ok(None)
    }

    /// Submits a human operator decision against `interrupt_id`, enforces quorum deduplication,
    /// injects approved `StatePatch` overrides and frontier redirections, records audit events
    /// in the hash-chained `EventJournal`, and resumes the paused workflow!
    pub async fn submit_decision(
        &self,
        interrupt_id: &str,
        decision: HumanApprovalDecision,
        config: ExecutionConfig,
    ) -> WorkflowResult<InterruptResolutionOutcome<S>> {
        let mut ticket = self.inbox.get_ticket(interrupt_id)?.ok_or_else(|| {
            WorkflowError::execution(ExecutionError::PersistenceFailed {
                message: format!("approval ticket `{interrupt_id}` not found"),
            })
        })?;

        if !ticket.status.is_open() {
            return Err(WorkflowError::persistence(format!(
                "approval ticket `{interrupt_id}` is already closed with status {:?}",
                ticket.status
            )));
        }
        let now = current_epoch_ms();
        if let Some(exp) = ticket.expires_at_ms
            && now >= exp
        {
            ticket.status = ApprovalTicketStatus::Expired;
            ticket.resolved_at_ms = Some(now);
            self.inbox.upsert_ticket(&ticket)?;
            return Err(WorkflowError::persistence(format!(
                "approval ticket `{interrupt_id}` expired at {exp}"
            )));
        }

        match decision {
            HumanApprovalDecision::Escalate {
                reviewer_id,
                target_queue,
                note,
            } => {
                ticket.status = ApprovalTicketStatus::Escalated;
                ticket.escalation_queue = Some(target_queue);
                ticket.votes.push(ReviewerVote {
                    reviewer_id,
                    approved: false,
                    comment: Some(format!("ESCALATED: {note}")),
                    state_overrides: StatePatch::new(),
                    redirect_frontier: None,
                    voted_at_ms: now,
                });
                self.inbox.upsert_ticket(&ticket)?;
                Ok(InterruptResolutionOutcome::AwaitingAdditionalQuorum { ticket })
            }
            HumanApprovalDecision::Reject {
                reviewer_id,
                reason,
            } => {
                ticket.status = ApprovalTicketStatus::Rejected;
                ticket.resolved_at_ms = Some(now);
                ticket.votes.push(ReviewerVote {
                    reviewer_id: reviewer_id.clone(),
                    approved: false,
                    comment: Some(reason),
                    state_overrides: StatePatch::new(),
                    redirect_frontier: None,
                    voted_at_ms: now,
                });
                self.inbox.upsert_ticket(&ticket)?;

                // Seal run checkpoint as Cancelled and record rejection in EventJournal.
                if let Some(latest) = self
                    .runner
                    .checkpoint_store()
                    .latest_for_run(&ticket.run_id)?
                {
                    let mut cancelled_ckpt = latest.run_checkpoint.clone();
                    cancelled_ckpt.status = RunStatus::Cancelled;
                    cancelled_ckpt.pending_interrupt = None;
                    cancelled_ckpt.frontier.clear();
                    let rec = CheckpointRecord::new(
                        &latest.thread_id,
                        Some(latest.checkpoint_id),
                        cancelled_ckpt,
                    )
                    .with_tag("human_rejected");
                    self.runner.checkpoint_store().save(&rec)?;
                }
                self.runner.event_journal().append(
                    &ticket.run_id,
                    ticket.superstep,
                    JournalEventPayload::HumanInterruptResolved {
                        interrupt_id: ticket.interrupt_id.clone(),
                        approved: false,
                        approver: Some(reviewer_id),
                        injected_updates: BTreeMap::new(),
                    },
                )?;
                Ok(InterruptResolutionOutcome::RejectedAndCancelled { ticket })
            }
            HumanApprovalDecision::Approve {
                reviewer_id,
                comment,
            } => {
                self.apply_positive_vote(
                    &mut ticket,
                    ReviewerVote {
                        reviewer_id,
                        approved: true,
                        comment,
                        state_overrides: StatePatch::new(),
                        redirect_frontier: None,
                        voted_at_ms: now,
                    },
                    false,
                    config,
                )
                .await
            }
            HumanApprovalDecision::EditAndResume {
                reviewer_id,
                comment,
                state_overrides,
                redirect_frontier,
            } => {
                let has_edits = !state_overrides.is_empty() || redirect_frontier.is_some();
                self.apply_positive_vote(
                    &mut ticket,
                    ReviewerVote {
                        reviewer_id,
                        approved: true,
                        comment,
                        state_overrides,
                        redirect_frontier,
                        voted_at_ms: now,
                    },
                    has_edits,
                    config,
                )
                .await
            }
        }
    }

    async fn apply_positive_vote(
        &self,
        ticket: &mut ApprovalTicket,
        vote: ReviewerVote,
        edited: bool,
        config: ExecutionConfig,
    ) -> WorkflowResult<InterruptResolutionOutcome<S>> {
        // Replace existing vote from the same reviewer so one reviewer cannot satisfy multi-quorum twice.
        ticket.votes.retain(|v| v.reviewer_id != vote.reviewer_id);
        let approver_name = vote.reviewer_id.clone();
        ticket.votes.push(vote);

        if !ticket.has_reached_quorum() {
            self.inbox.upsert_ticket(ticket)?;
            return Ok(InterruptResolutionOutcome::AwaitingAdditionalQuorum {
                ticket: ticket.clone(),
            });
        }

        ticket.status = if edited {
            ApprovalTicketStatus::EditedAndApproved
        } else {
            ApprovalTicketStatus::Approved
        };
        ticket.resolved_at_ms = Some(current_epoch_ms());
        self.inbox.upsert_ticket(ticket)?;

        // Consolidate all approved state overrides & last frontier redirect across votes.
        let mut combined_patch = StatePatch::new();
        let mut final_redirect: Option<BTreeSet<NodeId>> = None;
        for v in &ticket.votes {
            if v.approved {
                combined_patch.merge_from(v.state_overrides.clone());
                if let Some(targets) = &v.redirect_frontier {
                    final_redirect = Some(
                        targets
                            .iter()
                            .filter(|n| !n.is_end())
                            .cloned()
                            .collect(),
                    );
                }
            }
        }

        let latest = self
            .runner
            .checkpoint_store()
            .latest_for_run(&ticket.run_id)?
            .ok_or_else(|| {
                WorkflowError::persistence(format!(
                    "missing paused checkpoint for run `{}`",
                    ticket.run_id
                ))
            })?;

        let mut updated_ckpt = latest.run_checkpoint.clone();
        if !combined_patch.is_empty() {
            let mut reg = self.runner.graph().plan().channel_prototype.clone();
            reg.import_checkpoint(&updated_ckpt.registry_checkpoint)?;
            let writes = combined_patch
                .clone()
                .into_channel_writes(&ticket.node_id, ticket.superstep);
            reg.commit_superstep_writes(ticket.superstep, &writes)?;
            updated_ckpt.registry_checkpoint = reg.export_checkpoint();
        }
        if let Some(override_frontier) = final_redirect {
            updated_ckpt.frontier = override_frontier;
        }
        updated_ckpt.pending_interrupt = None;
        updated_ckpt.status = RunStatus::Running;

        let approved_rec = CheckpointRecord::new(
            &latest.thread_id,
            Some(latest.checkpoint_id),
            updated_ckpt,
        )
        .with_tag("human_approved");
        self.runner.checkpoint_store().save(&approved_rec)?;

        self.runner.event_journal().append(
            &ticket.run_id,
            ticket.superstep,
            JournalEventPayload::HumanInterruptResolved {
                interrupt_id: ticket.interrupt_id.clone(),
                approved: true,
                approver: Some(approver_name),
                injected_updates: combined_patch.updates,
            },
        )?;

        let resumed_report = self.runner.recover_run(&ticket.run_id, config).await?;
        let _ = self.register_if_interrupted(&ticket.thread_id, &resumed_report)?;

        Ok(InterruptResolutionOutcome::Resumed {
            ticket: ticket.clone(),
            report: resumed_report,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::graph::StateGraph;
    use crate::workflow_graph::registry::TypedClosureNode;
    use crate::workflow_graph::types::NodeMetadata;
    use serde::{Deserialize, Serialize};

    #[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
    struct WireTransferState {
        amount_usd: f64,
        recipient: String,
        executed: bool,
    }

    #[tokio::test]
    async fn human_in_the_loop_quorum_breakpoint_edits_payload_and_resumes() {
        let mut g = StateGraph::<WireTransferState>::new("wire_approval").unwrap();
        let prepare_handler = Arc::new(TypedClosureNode::new(
            |st: WireTransferState, _req| async move { Ok(st) },
        ));
        let guarded = Arc::new(BreakpointWrappedNode::new(
            prepare_handler,
            BreakpointCondition::WhenNumericChannelExceeds {
                channel: "amount_usd".to_owned(),
                threshold: 1_000.0,
                prompt: "Approve high-value wire transfer?".to_owned(),
            },
        ));

        g.add_handler_node("prepare_wire", NodeMetadata::default(), guarded)
            .unwrap()
            .add_node("execute_wire", |mut st, _req| async move {
                st.executed = true;
                Ok(st)
            })
            .unwrap()
            .add_entry_edge("prepare_wire")
            .unwrap()
            .add_edge("prepare_wire", "execute_wire")
            .unwrap()
            .add_finish_edge("execute_wire")
            .unwrap();

        let runner = Arc::new(DurableWorkflowRunner::new_in_memory(g.compile().unwrap()));
        let inbox = Arc::new(SqliteApprovalInboxStore::open_in_memory().unwrap());
        let hitl = HumanInTheLoopController::new(runner, inbox).with_quorum(2);

        let (paused, ticket_opt) = hitl
            .start_managed_run(
                "banking-thread",
                WireTransferState {
                    amount_usd: 5_000.0,
                    recipient: "vendor_x".to_owned(),
                    executed: false,
                },
                ExecutionConfig::default(),
            )
            .await
            .unwrap();
        assert_eq!(paused.status, RunStatus::Interrupted);
        let ticket = ticket_opt.unwrap();

        // First vote (1 of 2 quorum) keeps run paused.
        let step1 = hitl
            .submit_decision(
                &ticket.interrupt_id,
                HumanApprovalDecision::Approve {
                    reviewer_id: "alice".to_owned(),
                    comment: Some("looks reasonable".to_owned()),
                },
                ExecutionConfig::default(),
            )
            .await
            .unwrap();
        assert!(matches!(
            step1,
            InterruptResolutionOutcome::AwaitingAdditionalQuorum { .. }
        ));

        // Second vote caps amount_usd at 4,200 and satisfies 2-of-2 quorum -> resumes!
        let step2 = hitl
            .submit_decision(
                &ticket.interrupt_id,
                HumanApprovalDecision::EditAndResume {
                    reviewer_id: "bob".to_owned(),
                    comment: Some("capped to contract ceiling".to_owned()),
                    state_overrides: StatePatch::new().set("amount_usd", 4_200.0).unwrap(),
                    redirect_frontier: None,
                },
                ExecutionConfig::default(),
            )
            .await
            .unwrap();

        match step2 {
            InterruptResolutionOutcome::Resumed { report, ticket } => {
                assert_eq!(ticket.status, ApprovalTicketStatus::EditedAndApproved);
                assert_eq!(report.status, RunStatus::Completed);
                assert!(report.final_state.executed);
                assert!((report.final_state.amount_usd - 4_200.0).abs() < f64::EPSILON);
            }
            other => panic!("expected Resumed, got {other:?}"),
        }
    }
}
