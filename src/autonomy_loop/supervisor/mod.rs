pub mod async_poller;
pub mod budget_guard;
pub mod checkpoint_store;
pub mod digest_reporter;
pub mod dod_gate;
pub mod escalation_router;
pub mod loop_breaker;
pub mod session_runner;

pub use async_poller::{
    AdaptiveAsyncPoller, AsyncPollerConfig, ExternalJobState, PollScheduleDecision,
    TrackedAsyncJob,
};
pub use budget_guard::{
    BudgetConsumption, BudgetVerdict, BurnRateForecast, OvernightBudgetGuard,
    OvernightBudgetLimits,
};
pub use checkpoint_store::{
    CheckpointRecord, DurableCheckpointStore, DurableSessionHeader, IdempotencyReceipt,
    SessionHeartbeatLease,
};
pub use digest_reporter::{
    DigestDeltaSummary, DigestSeverity, DigestThrottleConfig, MilestoneDigestReporter,
    MilestoneEvent, StructuredDigestPayload,
};
pub use dod_gate::{
    DefinitionOfDoneGate, DodCheckCategory, DodCheckItem, DodGateConfig, DodRejectionDirective,
    DodVerificationReport,
};
pub use escalation_router::{
    EscalationTicket, EscalationUrgency, HumanActionQuestion, MorningHandoffPackage,
    OvernightEscalationRouter,
};
pub use loop_breaker::{
    ActionObservationTrace, LoopBreakerConfig, LoopIntervention, OpenHandsLoopBreaker,
    StuckPatternKind,
};
pub use session_runner::{
    OperatorCommand, OvernightGoalSupervisor, SupervisorPhase, SupervisorStepOutcome,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autonomy_loop::crystallizer::VoyagerSkillCrystallizer;
    use crate::autonomy_loop::htn::{
        AcceptanceCriterion, AcceptanceSuite, CompoundTask, ConditionExpr, DecomposerConfig,
        DecompositionMethod, EffectOp, HtnDomain, HtnGoalPlanner, OrderingConstraint,
        PrimitiveOperator, ReplanConfig, ResourceQuota, SubtaskSpec, TaskContract, TaskSignature,
        TodoState, WorldState,
    };
    use crate::autonomy_loop::reasoning::{
        DeliberativeReasoner, DomainRolloutSimulator, HtnReasoningBridge,
    };
    use crate::autonomy_loop::{EnvironmentFeedback, GoalSpec};

    fn build_overnight_supervisor_domain() -> HtnDomain {
        let mut domain = HtnDomain::new("overnight_delivery");

        let implement_patch = PrimitiveOperator::new(
            "implement_patch",
            vec!["module".into()],
            "code_editor",
        )
        .with_duration_ms(1_000)
        .with_contract(
            TaskContract::new().with_effect(EffectOp::set_bool("code.?module.patched", true)),
        );

        let verify_build = PrimitiveOperator::new(
            "verify_build_and_tests",
            vec!["module".into()],
            "cargo_runner",
        )
        .with_duration_ms(2_000)
        .with_contract(
            TaskContract::new()
                .with_precondition("patched", ConditionExpr::bool_true("code.?module.patched"))
                .with_effect(EffectOp::set_bool("code.?module.green", true)),
        );

        domain.register_primitive(implement_patch).unwrap();
        domain.register_primitive(verify_build).unwrap();

        domain
            .register_compound(CompoundTask::new(
                "deliver_module",
                1,
                "Patch and verify module",
            ))
            .unwrap();
        domain
            .register_method(
                DecompositionMethod::new("m_deliver", "deliver_module", vec!["module".into()])
                    .with_partial_order_subtasks(
                        vec![
                            SubtaskSpec::new(
                                "patch",
                                TaskSignature::ground("implement_patch", &["?module"]),
                            ),
                            SubtaskSpec::new(
                                "verify",
                                TaskSignature::ground("verify_build_and_tests", &["?module"]),
                            ),
                        ],
                        vec![OrderingConstraint::new("patch", "verify")],
                    ),
            )
            .unwrap();
        domain
    }

    #[test]
    fn sqlite_lease_fencing_crash_takeover_and_idempotency_journal() {
        let store = DurableCheckpointStore::open_in_memory(5_000).unwrap();
        let lease_w1 = store
            .acquire_or_takeover_lease("sess-1", "goal-1", "worker-alpha", "executing_plan", 1_000)
            .unwrap();
        assert_eq!(lease_w1.lease_epoch, 1);

        // Competing worker cannot steal an unexpired lease!
        assert!(store
            .acquire_or_takeover_lease("sess-1", "goal-1", "worker-beta", "executing_plan", 3_000)
            .is_err());

        // Commit idempotent step receipt before crash.
        store
            .record_idempotent_step(&IdempotencyReceipt {
                session_id: "sess-1".into(),
                idempotency_key: "step-key-01".into(),
                dag_node_id: "htn_0002".into(),
                status_label: "succeeded".into(),
                output_payload_json: "{\"built\":true}".into(),
                committed_at_ms: 3_500,
            })
            .unwrap();

        // After TTL expires (`now_ms = 7_000 >= 6_000`), `worker-beta` takes over at epoch 2
        // and fences out zombie `worker-alpha`!
        let lease_w2 = store
            .acquire_or_takeover_lease("sess-1", "goal-1", "worker-beta", "executing_plan", 7_000)
            .unwrap();
        assert_eq!(lease_w2.lease_epoch, 2);
        assert!(store.renew_heartbeat(&lease_w1, "executing_plan", 7_100).is_err());

        let receipt = store
            .lookup_idempotency_receipt("sess-1", "step-key-01")
            .unwrap()
            .unwrap();
        assert_eq!(receipt.dag_node_id, "htn_0002");
    }

    #[test]
    fn openhands_loop_breaker_detects_abab_oscillation_and_escalates_ladder() {
        let mut breaker = OpenHandsLoopBreaker::new(LoopBreakerConfig {
            max_interventions_before_quarantine: 4,
            ..LoopBreakerConfig::default()
        });

        // Feed A -> B -> A -> B -> A -> B -> A without forward progress!
        let actions = ["edit_cfg", "revert_cfg", "edit_cfg", "revert_cfg", "edit_cfg", "revert_cfg", "edit_cfg"];
        let states = ["fp_a", "fp_b", "fp_a", "fp_b", "fp_a", "fp_b", "fp_a"];
        let mut interventions = Vec::new();

        for (i, (&act, &fp)) in actions.iter().zip(states.iter()).enumerate() {
            let trace = ActionObservationTrace::new((i + 1) as u64, act, "same output", fp, 20.0);
            interventions.push(breaker.observe_step(trace));
        }

        assert!(matches!(interventions[3], LoopIntervention::InjectSteeringHint { .. }));
        assert!(matches!(
            interventions[4],
            LoopIntervention::PerturbBeamAndBlacklistActions { .. }
        ));
        assert!(matches!(
            interventions[5],
            LoopIntervention::ForceReflexionAndMctsReplan { .. }
        ));
        assert!(matches!(
            interventions[6],
            LoopIntervention::HardQuarantineStop { .. }
        ));
    }

    #[test]
    fn adaptive_async_poller_boosts_near_eta_window_and_times_out_hung_jobs() {
        let mut poller = AdaptiveAsyncPoller::new(AsyncPollerConfig {
            initial_interval_ms: 4_000,
            max_interval_ms: 30_000,
            fast_eta_window_interval_ms: 1_000,
            jitter_fraction: 0.0,
            default_hard_timeout_ms: 50_000,
            ..AsyncPollerConfig::default()
        });

        poller
            .register_job(
                "ci-run-77",
                "github_actions",
                Some("htn_0003".into()),
                Some(20_000),
                Some(40_000),
                1_000,
            )
            .unwrap();

        // Inside `[0.80 * 20_000, 1.30 * 20_000]` (`elapsed = 18_000` at `now = 19_000`),
        // polling interval shrinks to `fast_eta_window_interval_ms` (1_000 ms)!
        let updated = poller
            .record_poll_observation("ci-run-77", ExternalJobState::Running, "running tests", 19_000)
            .unwrap();
        assert_eq!(updated.current_interval_ms, 1_000);
        assert_eq!(updated.next_poll_at_ms, 20_000);

        // Exceeding `hard_timeout_ms` (40_000 ms) marks job TimedOut and drains active queue.
        let decision = poller.next_wake_decision(45_000);
        assert_eq!(decision, PollScheduleDecision::NoActiveJobs);
        assert_eq!(
            poller.get_job("ci-run-77").unwrap().state,
            ExternalJobState::TimedOut
        );
    }

    #[test]
    fn overnight_goal_supervisor_enforces_dod_gate_recovers_crash_and_emits_digest() {
        let domain = build_overnight_supervisor_domain();
        let mut suite = AcceptanceSuite::new("g-overnight");
        suite.add_criterion(AcceptanceCriterion::mandatory(
            "ac-green",
            "Module patched and green",
            ConditionExpr::bool_true("code.router.green"),
        ));

        let goal = GoalSpec::new(
            "g-overnight",
            "Overnight Router Upgrade",
            "Implement and verify router upgrade overnight",
            TaskSignature::ground("deliver_module", &["router"]),
        );

        let planner = HtnGoalPlanner::initialize(
            domain,
            DecomposerConfig::default(),
            ResourceQuota::default(),
            ReplanConfig::default(),
            goal,
            WorldState::new(),
            suite,
            1_000,
        )
        .unwrap();

        let store = DurableCheckpointStore::open_in_memory(10_000).unwrap();
        let mut sup = OvernightGoalSupervisor::start_new(
            "overnight-01",
            "daemon-1",
            "linux_x86_64",
            store,
            planner,
            DeliberativeReasoner::default(),
            HtnReasoningBridge::default(),
            DomainRolloutSimulator::default(),
            VoyagerSkillCrystallizer::new(),
            OvernightBudgetGuard::new(OvernightBudgetLimits::default(), 1_000),
            OpenHandsLoopBreaker::default(),
            AdaptiveAsyncPoller::default(),
            MilestoneDigestReporter::new("overnight-01", DigestThrottleConfig::default(), 1_000),
            DefinitionOfDoneGate::default(),
            1_000,
        )
        .unwrap();

        // Step 1: implement_patch succeeds (NO artifact attached yet).
        let (_, b1) = sup.planner.next_dispatch().unwrap();
        let n1 = b1.selected_node_ids[0].clone();
        sup.planner.start_tasks(std::slice::from_ref(&n1), 1_500).unwrap();
        let out1 = sup
            .process_step_feedback(
                "idem-1",
                &EnvironmentFeedback::success(&n1, 500, 2_000),
                1_200,
                5_000,
            )
            .unwrap();
        assert_eq!(out1.phase, SupervisorPhase::ExecutingPlan);

        // Simulate daemon crash & lease expiry at `now = 15_000`, recovered by `daemon-2`!
        let cp_id = sup.recover_from_crash("daemon-2", 15_000).unwrap();
        assert!(cp_id >= 1);
        assert_eq!(sup.lease.lease_epoch, 2);
        assert!(sup.check_step_already_committed("idem-1").unwrap().is_some());

        // Step 2: verify_build_and_tests finishes WITHOUT attaching verification artifact ->
        // DoD Gate MUST reject premature completion and inject a remediation Todo item!
        let (_, b2) = sup.planner.next_dispatch().unwrap();
        let n2 = b2.selected_node_ids[0].clone();
        sup.planner.start_tasks(std::slice::from_ref(&n2), 15_200).unwrap();
        let out2 = sup
            .process_step_feedback(
                "idem-2",
                &EnvironmentFeedback::success(&n2, 800, 16_000),
                1_500,
                6_000,
            )
            .unwrap();
        assert_eq!(out2.phase, SupervisorPhase::ExecutingPlan);
        assert!(!out2.dod_report.unwrap().approved_to_complete);

        // Attach the required verification artifact + resolve the DoD remediation Todo, then finalize!
        sup.enqueue_operator_command(OperatorCommand::AttachVerificationArtifact {
            uri: "artifact://cargo-test-report.json".into(),
        });
        let rem_ids: Vec<String> = sup
            .planner
            .todo_ledger
            .items()
            .keys()
            .filter(|id| id.starts_with("dod_rem_"))
            .cloned()
            .collect();
        for rid in rem_ids {
            sup.planner
                .todo_ledger
                .transition(&rid, TodoState::InProgress, "attaching report", 16_500)
                .unwrap();
            sup.planner
                .todo_ledger
                .transition(&rid, TodoState::Completed, "report attached", 16_600)
                .unwrap();
        }

        let final_dod = sup.verify_and_finalize(17_000).unwrap();
        assert!(final_dod.approved_to_complete);
        assert_eq!(sup.phase, SupervisorPhase::Completed);
        assert!(!sup.digest_reporter.emitted_digests().is_empty());
    }
}
