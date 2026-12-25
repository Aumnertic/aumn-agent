use std::collections::{BTreeSet, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::crystallizer::{
    ExecutionTrajectory, TrajectoryStep, VoyagerSkillCrystallizer,
};
use crate::autonomy_loop::htn::plan_coordinator::HtnGoalPlanner;
use crate::autonomy_loop::htn::world_state::StateValue;
use crate::autonomy_loop::reasoning::{
    DeliberativeReasoner, DomainRolloutSimulator, HtnReasoningBridge, PlanIntervention,
};
use crate::autonomy_loop::supervisor::async_poller::{
    AdaptiveAsyncPoller, PollScheduleDecision,
};
use crate::autonomy_loop::supervisor::budget_guard::{BudgetVerdict, OvernightBudgetGuard};
use crate::autonomy_loop::supervisor::checkpoint_store::{
    DurableCheckpointStore, IdempotencyReceipt, SessionHeartbeatLease,
};
use crate::autonomy_loop::supervisor::digest_reporter::{
    DigestSeverity, MilestoneDigestReporter, StructuredDigestPayload,
};
use crate::autonomy_loop::supervisor::dod_gate::{
    DefinitionOfDoneGate, DodVerificationReport,
};
use crate::autonomy_loop::supervisor::loop_breaker::{
    ActionObservationTrace, LoopIntervention, OpenHandsLoopBreaker,
};
use crate::autonomy_loop::{
    AutonomyError, AutonomyResult, EnvironmentFeedback, ExecutionStatus,
};

/// Macroscopic execution phase of an overnight `/goal` autonomous session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SupervisorPhase {
    ExecutingPlan,
    WaitingExternalAsync,
    DeliberativeRecovery,
    VerifyingDefinitionOfDone,
    CrystallizingSkills,
    Completed,
    PausedByOperator,
    HaltedBudgetOrQuarantine,
}

impl SupervisorPhase {
    pub fn is_terminal_or_halted(self) -> bool {
        matches!(self, Self::Completed | Self::HaltedBudgetOrQuarantine)
    }
}

impl fmt::Display for SupervisorPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let label = match self {
            Self::ExecutingPlan => "executing_plan",
            Self::WaitingExternalAsync => "waiting_external_async",
            Self::DeliberativeRecovery => "deliberative_recovery",
            Self::VerifyingDefinitionOfDone => "verifying_definition_of_done",
            Self::CrystallizingSkills => "crystallizing_skills",
            Self::Completed => "completed",
            Self::PausedByOperator => "paused_by_operator",
            Self::HaltedBudgetOrQuarantine => "halted_budget_or_quarantine",
        };
        f.write_str(label)
    }
}

/// Live steering command queued by a human operator while `/goal` runs overnight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "operator_cmd", rename_all = "snake_case")]
pub enum OperatorCommand {
    Pause { reason: String },
    Resume,
    InjectWorldFact { key: String, value: StateValue },
    AttachVerificationArtifact { uri: String },
    ExtendWallClockMs { extra_ms: u64 },
    Abort { reason: String },
}

/// Structured status returned after advancing the `OvernightGoalSupervisor` by one step/observation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SupervisorStepOutcome {
    pub tick: u64,
    pub phase: SupervisorPhase,
    pub budget_verdict: BudgetVerdict,
    pub loop_intervention: LoopIntervention,
    pub plan_intervention: Option<PlanIntervention>,
    pub async_poll_decision: PollScheduleDecision,
    pub dod_report: Option<DodVerificationReport>,
    pub emitted_digest: Option<StructuredDigestPayload>,
    pub promoted_skills: Vec<String>,
    pub checkpoint_id: Option<i64>,
}

/// Long-Horizon Overnight `/goal` Autonomous Supervisor orchestrating HTN planning, MCTS/Reflexion
/// recovery, Voyager skill crystallization, SQLite fenced heartbeats, loop breaking, async job polling,
/// milestone digest briefings, and 6-pillar Definition-of-Done verification.
pub struct OvernightGoalSupervisor {
    pub session_id: String,
    pub worker_id: String,
    pub environment_fingerprint: String,
    pub phase: SupervisorPhase,
    pub tick_counter: u64,
    pub lease: SessionHeartbeatLease,
    pub checkpoint_interval_ticks: u64,
    pub store: DurableCheckpointStore,
    pub planner: HtnGoalPlanner,
    pub reasoner: DeliberativeReasoner,
    pub bridge: HtnReasoningBridge,
    pub simulator: DomainRolloutSimulator,
    pub crystallizer: VoyagerSkillCrystallizer,
    pub budget_guard: OvernightBudgetGuard,
    pub loop_breaker: OpenHandsLoopBreaker,
    pub async_poller: AdaptiveAsyncPoller,
    pub digest_reporter: MilestoneDigestReporter,
    pub dod_gate: DefinitionOfDoneGate,
    collected_artifacts: BTreeSet<String>,
    trajectory_steps: Vec<TrajectoryStep>,
    operator_queue: VecDeque<OperatorCommand>,
}

impl OvernightGoalSupervisor {
    /// Starts a new durable overnight `/goal` session, acquiring a SQLite lease and writing checkpoint #1.
    #[allow(clippy::too_many_arguments)]
    pub fn start_new(
        session_id: impl Into<String>,
        worker_id: impl Into<String>,
        environment_fingerprint: impl Into<String>,
        store: DurableCheckpointStore,
        planner: HtnGoalPlanner,
        reasoner: DeliberativeReasoner,
        bridge: HtnReasoningBridge,
        simulator: DomainRolloutSimulator,
        crystallizer: VoyagerSkillCrystallizer,
        budget_guard: OvernightBudgetGuard,
        loop_breaker: OpenHandsLoopBreaker,
        async_poller: AdaptiveAsyncPoller,
        digest_reporter: MilestoneDigestReporter,
        dod_gate: DefinitionOfDoneGate,
        now_ms: u64,
    ) -> AutonomyResult<Self> {
        let sid = session_id.into();
        let wid = worker_id.into();
        let phase = SupervisorPhase::ExecutingPlan;
        let lease = store.acquire_or_takeover_lease(
            &sid,
            &planner.goal.goal_id,
            &wid,
            &phase.to_string(),
            now_ms,
        )?;
        let init_snap = planner.snapshot();
        store.save_checkpoint(&lease, &phase.to_string(), &init_snap, now_ms)?;

        Ok(Self {
            session_id: sid,
            worker_id: wid,
            environment_fingerprint: environment_fingerprint.into(),
            phase,
            tick_counter: 0,
            lease,
            checkpoint_interval_ticks: 1,
            store,
            planner,
            reasoner,
            bridge,
            simulator,
            crystallizer,
            budget_guard,
            loop_breaker,
            async_poller,
            digest_reporter,
            dod_gate,
            collected_artifacts: BTreeSet::new(),
            trajectory_steps: Vec::new(),
            operator_queue: VecDeque::new(),
        })
    }

    /// Crash-recovery entrypoint: takes over an expired lease for `session_id` as `new_worker_id`
    /// and restores `planner` state (`world_state`, `tree`, `dag`, `todo_ledger`, `acceptance_suite`)
    /// from the latest durable SQLite checkpoint!
    pub fn recover_from_crash(
        &mut self,
        new_worker_id: impl Into<String>,
        now_ms: u64,
    ) -> AutonomyResult<i64> {
        let wid = new_worker_id.into();
        let new_lease = self.store.acquire_or_takeover_lease(
            &self.session_id,
            &self.planner.goal.goal_id,
            &wid,
            &self.phase.to_string(),
            now_ms,
        )?;

        let cp = self
            .store
            .load_latest_checkpoint(&self.session_id)?
            .ok_or_else(|| {
                AutonomyError::Persistence(format!(
                    "no checkpoint found to recover session `{}`",
                    self.session_id
                ))
            })?;

        self.worker_id = wid;
        self.lease = new_lease;
        self.planner.goal = cp.planner_snapshot.goal;
        self.planner.world_state = cp.planner_snapshot.world_state;
        self.planner.tree = cp.planner_snapshot.tree;
        self.planner.dag = cp.planner_snapshot.dag;
        self.planner.todo_ledger = cp.planner_snapshot.todo_ledger;
        self.planner.acceptance_suite = cp.planner_snapshot.acceptance_suite;

        self.digest_reporter.record_event(
            DigestSeverity::WarningAttention,
            "crash_recovered",
            format!(
                "Recovered session `{}` at checkpoint #{} under lease epoch {}",
                self.session_id, cp.checkpoint_id, self.lease.lease_epoch
            ),
            now_ms,
        );

        Ok(cp.checkpoint_id)
    }

    pub fn enqueue_operator_command(&mut self, cmd: OperatorCommand) {
        self.operator_queue.push_back(cmd);
    }

    pub fn collected_artifacts(&self) -> &BTreeSet<String> {
        &self.collected_artifacts
    }

    /// Checks whether `idempotency_key` already committed before a crash so callers can skip re-running it.
    pub fn check_step_already_committed(
        &self,
        idempotency_key: &str,
    ) -> AutonomyResult<Option<IdempotencyReceipt>> {
        self.store
            .lookup_idempotency_receipt(&self.session_id, idempotency_key)
    }

    /// Advances the overnight `/goal` supervisor by ingesting an operator step's `EnvironmentFeedback`
    /// (plus token/cost accounting), renewing the SQLite heartbeat lease, running loop-breaking &
    /// HTN/MCTS recovery, verifying the 6-pillar Definition-of-Done gate once all DAG nodes finish,
    /// crystallizing Voyager skills upon verified completion, and emitting milestone digests.
    pub fn process_step_feedback(
        &mut self,
        idempotency_key: &str,
        feedback: &EnvironmentFeedback,
        tokens_used_delta: u64,
        cost_micro_usd_delta: u64,
    ) -> AutonomyResult<SupervisorStepOutcome> {
        let now_ms = feedback.timestamp_ms;
        self.tick_counter += 1;

        // 1. Drain any pending operator steering commands first.
        self.drain_operator_commands(now_ms);
        self.lease = self
            .store
            .renew_heartbeat(&self.lease, &self.phase.to_string(), now_ms)?;

        if self.phase == SupervisorPhase::PausedByOperator
            || self.phase == SupervisorPhase::HaltedBudgetOrQuarantine
        {
            let verdict = self.budget_guard.evaluate(now_ms);
            let poll = self.async_poller.next_wake_decision(now_ms);
            return Ok(SupervisorStepOutcome {
                tick: self.tick_counter,
                phase: self.phase,
                budget_verdict: verdict,
                loop_intervention: LoopIntervention::ContinueNormal,
                plan_intervention: None,
                async_poll_decision: poll,
                dod_report: None,
                emitted_digest: None,
                promoted_skills: Vec::new(),
                checkpoint_id: None,
            });
        }

        // 2. Record artifacts and idempotency journal entry.
        for uri in &feedback.artifact_uris {
            self.collected_artifacts.insert(uri.clone());
        }
        let step_failed = feedback.status != ExecutionStatus::Succeeded;
        self.store.record_idempotent_step(&IdempotencyReceipt {
            session_id: self.session_id.clone(),
            idempotency_key: idempotency_key.to_string(),
            dag_node_id: feedback.node_id.clone(),
            status_label: feedback.status.to_string(),
            output_payload_json: serde_json::to_string(&feedback.observed_facts)
                .unwrap_or_else(|_| "{}".to_string()),
            committed_at_ms: now_ms,
        })?;

        // 3. Evaluate resource & wall-clock budgets.
        let budget_verdict = self.budget_guard.record_step_usage(
            tokens_used_delta,
            1,
            cost_micro_usd_delta,
            step_failed,
            now_ms,
        );
        if !budget_verdict.allows_execution() {
            self.phase = SupervisorPhase::HaltedBudgetOrQuarantine;
            self.digest_reporter.record_event(
                DigestSeverity::CriticalBlocker,
                "budget_halted",
                format!("Session halted by budget governor: {budget_verdict:?}"),
                now_ms,
            );
            let cp_id = self.save_current_checkpoint(now_ms)?;
            let digest = self.digest_reporter.maybe_emit_digest(
                &self.planner,
                &self.phase.to_string(),
                &self.budget_guard.usage,
                None,
                true,
                now_ms,
            );
            return Ok(SupervisorStepOutcome {
                tick: self.tick_counter,
                phase: self.phase,
                budget_verdict,
                loop_intervention: LoopIntervention::ContinueNormal,
                plan_intervention: None,
                async_poll_decision: self.async_poller.next_wake_decision(now_ms),
                dod_report: None,
                emitted_digest: digest,
                promoted_skills: Vec::new(),
                checkpoint_id: Some(cp_id),
            });
        }

        // Capture trajectory trace for Voyager skill crystallization before mutating DAG.
        self.capture_trajectory_step(feedback);

        // 4. Process feedback through HTN + MCTS/Reflexion closed-loop bridge.
        let plan_intervention = self.bridge.handle_feedback_with_deliberation(
            &mut self.planner,
            &mut self.reasoner,
            &self.simulator,
            &[],
            feedback,
        )?;

        if matches!(
            plan_intervention,
            PlanIntervention::SplicedDeliberativePlan { .. }
        ) {
            self.phase = SupervisorPhase::DeliberativeRecovery;
            self.digest_reporter.record_event(
                DigestSeverity::MilestoneReached,
                "mcts_recovery_splice",
                "Spliced MCTS deliberative recovery plan after HTN method failure",
                now_ms,
            );
        } else {
            self.phase = SupervisorPhase::ExecutingPlan;
        }

        // 5. Evaluate OpenHands stuck / A-B-A-B oscillation loop breaker.
        let action_sig = self
            .planner
            .dag
            .get_node(&feedback.node_id)
            .map_or_else(|| feedback.node_id.clone(), |n| n.signature.to_string());
        let progress_pct = self.planner.todo_ledger.rollup_stats().weighted_progress_pct;
        let loop_trace = ActionObservationTrace::new(
            self.tick_counter,
            &action_sig,
            &feedback.diagnostic_summary,
            self.planner.world_state.fingerprint(),
            progress_pct,
        );
        let loop_intervention = self.loop_breaker.observe_step(loop_trace);

        if let LoopIntervention::HardQuarantineStop { ref reason, .. } = loop_intervention {
            self.phase = SupervisorPhase::HaltedBudgetOrQuarantine;
            self.digest_reporter.record_event(
                DigestSeverity::CriticalBlocker,
                "loop_quarantined",
                format!("Loop breaker quarantined session: {reason}"),
                now_ms,
            );
        }

        // 6. Check external async jobs; if DAG is done and no async jobs remain, run Definition-of-Done Gate!
        let async_poll_decision = self.async_poller.next_wake_decision(now_ms);
        if self.phase != SupervisorPhase::HaltedBudgetOrQuarantine
            && !matches!(async_poll_decision, PollScheduleDecision::NoActiveJobs)
            && self.planner.dag.ready_nodes().is_empty()
        {
            self.phase = SupervisorPhase::WaitingExternalAsync;
        }

        let mut dod_report = None;
        let mut promoted_skills = Vec::new();

        if self.phase != SupervisorPhase::HaltedBudgetOrQuarantine
            && self.planner.dag.is_all_completed()
            && matches!(async_poll_decision, PollScheduleDecision::NoActiveJobs)
        {
            self.phase = SupervisorPhase::VerifyingDefinitionOfDone;
            let report = self.dod_gate.verify(
                &mut self.planner,
                &self.async_poller,
                &self.collected_artifacts,
                now_ms,
            )?;

            if report.approved_to_complete {
                self.phase = SupervisorPhase::CrystallizingSkills;
                let episode = ExecutionTrajectory::new(
                    format!("ep_{}", self.session_id),
                    self.planner.goal.goal_id.clone(),
                    self.environment_fingerprint.clone(),
                    true,
                    self.trajectory_steps.clone(),
                    now_ms,
                );
                let cryst = self
                    .crystallizer
                    .ingest_and_crystallize(&[episode], now_ms)?;
                for sname in &cryst.skills_promoted {
                    self.digest_reporter.record_promoted_skill(sname.clone(), now_ms);
                }
                promoted_skills = cryst.skills_promoted;

                self.phase = SupervisorPhase::Completed;
                self.digest_reporter.record_event(
                    DigestSeverity::GoalCompleted,
                    "goal_completed",
                    format!(
                        "Verified all 6 Definition-of-Done gates for `{}`",
                        self.planner.goal.title
                    ),
                    now_ms,
                );
            } else {
                self.phase = SupervisorPhase::ExecutingPlan;
                self.digest_reporter.record_event(
                    DigestSeverity::WarningAttention,
                    "dod_rejected",
                    format!(
                        "Definition-of-Done gate rejected premature finish ({} directives queued)",
                        report.rejection_directives.len()
                    ),
                    now_ms,
                );
            }
            dod_report = Some(report);
        }

        // 7. Periodic or terminal durable SQLite checkpoint + milestone digest emission.
        let force_cp = self.phase.is_terminal_or_halted()
            || matches!(budget_verdict, BudgetVerdict::SoftWindDownWarning { .. })
            || self.tick_counter % self.checkpoint_interval_ticks.max(1) == 0;
        let checkpoint_id = if force_cp {
            Some(self.save_current_checkpoint(now_ms)?)
        } else {
            None
        };

        let forecast_ref = match &budget_verdict {
            BudgetVerdict::Healthy { forecast }
            | BudgetVerdict::SoftWindDownWarning { forecast, .. } => Some(forecast),
            BudgetVerdict::HardHaltExceeded { .. } => None,
        };
        let emitted_digest = self.digest_reporter.maybe_emit_digest(
            &self.planner,
            &self.phase.to_string(),
            &self.budget_guard.usage,
            forecast_ref,
            self.phase == SupervisorPhase::Completed,
            now_ms,
        );

        Ok(SupervisorStepOutcome {
            tick: self.tick_counter,
            phase: self.phase,
            budget_verdict,
            loop_intervention,
            plan_intervention: Some(plan_intervention),
            async_poll_decision,
            dod_report,
            emitted_digest,
            promoted_skills,
            checkpoint_id,
        })
    }

    /// Re-runs Definition-of-Done verification directly (e.g., after attaching final verification
    /// artifacts or resolving remediation Todo items once DAG tasks have already finished).
    pub fn verify_and_finalize(&mut self, now_ms: u64) -> AutonomyResult<DodVerificationReport> {
        self.drain_operator_commands(now_ms);
        self.lease = self
            .store
            .renew_heartbeat(&self.lease, &self.phase.to_string(), now_ms)?;
        let report = self.dod_gate.verify(
            &mut self.planner,
            &self.async_poller,
            &self.collected_artifacts,
            now_ms,
        )?;
        if report.approved_to_complete {
            self.phase = SupervisorPhase::Completed;
            self.digest_reporter.record_event(
                DigestSeverity::GoalCompleted,
                "goal_completed",
                format!("Finalized goal `{}` after remediation", self.planner.goal.title),
                now_ms,
            );
            self.save_current_checkpoint(now_ms)?;
            let _ = self.digest_reporter.maybe_emit_digest(
                &self.planner,
                &self.phase.to_string(),
                &self.budget_guard.usage,
                None,
                true,
                now_ms,
            );
        }
        Ok(report)
    }

    fn save_current_checkpoint(&self, now_ms: u64) -> AutonomyResult<i64> {
        let snap = self.planner.snapshot();
        self.store
            .save_checkpoint(&self.lease, &self.phase.to_string(), &snap, now_ms)
    }

    fn drain_operator_commands(&mut self, now_ms: u64) {
        while let Some(cmd) = self.operator_queue.pop_front() {
            match cmd {
                OperatorCommand::Pause { reason } => {
                    self.phase = SupervisorPhase::PausedByOperator;
                    self.digest_reporter.record_event(
                        DigestSeverity::WarningAttention,
                        "operator_pause",
                        format!("Operator paused session: {reason}"),
                        now_ms,
                    );
                }
                OperatorCommand::Resume => {
                    if self.phase == SupervisorPhase::PausedByOperator {
                        self.phase = SupervisorPhase::ExecutingPlan;
                    }
                }
                OperatorCommand::InjectWorldFact { key, value } => {
                    self.planner.world_state.set(key, value);
                }
                OperatorCommand::AttachVerificationArtifact { uri } => {
                    self.collected_artifacts.insert(uri);
                }
                OperatorCommand::ExtendWallClockMs { extra_ms } => {
                    self.budget_guard.extend_wall_clock_ms(extra_ms);
                }
                OperatorCommand::Abort { reason } => {
                    self.phase = SupervisorPhase::HaltedBudgetOrQuarantine;
                    self.digest_reporter.record_event(
                        DigestSeverity::CriticalBlocker,
                        "operator_abort",
                        reason,
                        now_ms,
                    );
                }
            }
        }
    }

    fn capture_trajectory_step(&mut self, feedback: &EnvironmentFeedback) {
        let Some(node) = self.planner.dag.get_node(&feedback.node_id) else {
            return;
        };
        let mut step = TrajectoryStep::new(
            self.trajectory_steps.len(),
            node.tool_binding.clone(),
            node.operator_name.clone(),
            feedback.status == ExecutionStatus::Succeeded,
            feedback.duration_ms,
        );
        for (k, v) in node.bindings.iter() {
            step.arguments.insert(k.to_string(), v.to_string());
        }
        self.trajectory_steps.push(step);
    }
}
