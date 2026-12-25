pub mod contracts;
pub mod dag;
pub mod decomposer;
pub mod domain;
pub mod plan_coordinator;
pub mod plan_inspector;
pub mod replanner;
pub mod scheduler;
pub mod todo_ledger;
pub mod world_state;

pub use contracts::{
    AcceptanceCriterion, AcceptanceSuite, ComparisonOp, ConditionExpr, ContractEvalReport,
    ContractViolation, EffectOp, TaskContract,
};
pub use dag::{
    CausalLink, CausalThreat, DagNode, DagNodeStatus, DynamicTaskDag, ThreatResolution,
};
pub use decomposer::{
    DecomposerConfig, DecompositionNode, DecompositionNodeKind, DecompositionStepTrace,
    DecompositionTree, HtnDecomposer,
};
pub use domain::{
    CompoundTask, DecompositionMethod, HtnDomain, OrderingConstraint, PrimitiveOperator,
    SubtaskSpec, TaskSignature, Term,
};
pub use plan_coordinator::{HtnGoalPlanner, PlannerSnapshot};
pub use plan_inspector::{BottleneckNode, HtnPlanInspector, PlanInspectionReport};
pub use replanner::{
    DiscrepancyKind, DynamicReplanner, ObservationDiscrepancy, ReplanAuditEntry, ReplanConfig,
    ReplanDecision, RepairStrategy,
};
pub use scheduler::{
    CriticalPathReport, CriticalPathScheduler, DispatchBatch, ResourceKind, ResourceQuota,
    TaskScheduleMetrics,
};
pub use todo_ledger::{
    EvidenceItem, TodoItem, TodoLedger, TodoPriority, TodoRollupStats, TodoState,
    TodoTransitionEvent,
};
pub use world_state::{FluentKey, StateDiff, StateSnapshot, StateValue, VariableBindings, WorldState};

use crate::autonomy_loop::{AutonomyResult, GoalSpec};

/// High-level HTN & Critical-Path DAG planner engine compiling a `GoalSpec` against an `HtnDomain`.
#[derive(Debug, Clone)]
pub struct HtnPlannerEngine {
    pub domain: HtnDomain,
    pub decomposer: HtnDecomposer,
    pub scheduler: CriticalPathScheduler,
}

impl HtnPlannerEngine {
    pub fn new(
        domain: HtnDomain,
        decomposer_cfg: DecomposerConfig,
        resource_quota: ResourceQuota,
    ) -> Self {
        Self {
            domain,
            decomposer: HtnDecomposer::new(decomposer_cfg),
            scheduler: CriticalPathScheduler::new(resource_quota),
        }
    }

    /// Decomposes `goal.root_task`, builds the partial-order execution `DynamicTaskDag`
    /// with causal-link protection, and computes initial CPM critical-path schedule metrics.
    pub fn compile_goal_plan(
        &self,
        goal: &GoalSpec,
        initial_state: &WorldState,
    ) -> AutonomyResult<(DecompositionTree, DynamicTaskDag, CriticalPathReport)> {
        let bindings = VariableBindings::new();
        let tree = self.decomposer.decompose(
            &self.domain,
            initial_state,
            &goal.root_task,
            &bindings,
        )?;
        let dag = tree.build_execution_dag(
            &self.domain,
            self.decomposer.config().infer_causal_links,
        )?;
        let cpm = self.scheduler.analyze(&dag, goal.deadline_ms)?;
        Ok((tree, dag, cpm))
    }

    /// Re-evaluates CPM metrics on a live `DynamicTaskDag` and selects the next concurrent dispatch batch.
    pub fn next_dispatch_batch(
        &self,
        dag: &DynamicTaskDag,
        remaining_budget_ms: Option<u64>,
    ) -> AutonomyResult<(CriticalPathReport, DispatchBatch)> {
        let report = self.scheduler.analyze(dag, remaining_budget_ms)?;
        let batch = self.scheduler.select_dispatch_batch(dag, &report);
        Ok((report, batch))
    }

    /// Generates an executive structural inspection report over the active plan.
    pub fn inspect_plan(
        &self,
        tree: &DecompositionTree,
        dag: &DynamicTaskDag,
        remaining_budget_ms: Option<u64>,
    ) -> AutonomyResult<PlanInspectionReport> {
        let cpm = self.scheduler.analyze(dag, remaining_budget_ms)?;
        Ok(HtnPlanInspector::inspect(tree, dag, &cpm))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autonomy_loop::AutonomyError;

    fn build_release_engineering_domain() -> HtnDomain {
        let mut domain = HtnDomain::new("release_engineering");

        // Primitive 1: fast cached build (requires `cache.warm == true`)
        let fast_build = PrimitiveOperator::new(
            "fast_cached_build",
            vec!["service".into()],
            "cargo_build_cached",
        )
        .with_duration_ms(1_500)
        .with_contract(
            TaskContract::new()
                .with_precondition(
                    "cache_must_be_warm",
                    ConditionExpr::bool_true("cache.?service.warm"),
                )
                .with_effect(EffectOp::set_bool("artifact.?service.built", true))
                .with_postcondition(
                    "artifact_exists",
                    ConditionExpr::bool_true("artifact.?service.built"),
                ),
        );

        // Primitive 2: clean full build (always works, warms cache too)
        let clean_build =
            PrimitiveOperator::new("clean_full_build", vec!["service".into()], "cargo_build")
                .with_duration_ms(5_000)
                .with_contract(
                    TaskContract::new()
                        .with_effect(EffectOp::set_bool("cache.?service.warm", true))
                        .with_effect(EffectOp::set_bool("artifact.?service.built", true)),
                );

        // Primitive 3: unit tests (requires artifact built)
        let run_unit_suite = PrimitiveOperator::new(
            "run_unit_suite",
            vec!["service".into()],
            "cargo_test_unit",
        )
        .with_duration_ms(3_000)
        .with_resource_demand(ResourceKind::ShellSubprocess, 1)
        .with_contract(
            TaskContract::new()
                .with_precondition(
                    "needs_artifact",
                    ConditionExpr::bool_true("artifact.?service.built"),
                )
                .with_effect(EffectOp::set_bool("verified.?service.unit", true)),
        );

        // Primitive 4: security audit (parallelizable once built!)
        let run_sec_audit =
            PrimitiveOperator::new("run_sec_audit", vec!["service".into()], "cargo_audit")
                .with_duration_ms(2_000)
                .with_resource_demand(ResourceKind::ShellSubprocess, 1)
                .with_contract(
                    TaskContract::new()
                        .with_precondition(
                            "needs_artifact",
                            ConditionExpr::bool_true("artifact.?service.built"),
                        )
                        .with_effect(EffectOp::set_bool("verified.?service.sec", true)),
                );

        // Primitive 5: publish release (requires both unit & security checks)
        let publish_release = PrimitiveOperator::new(
            "publish_release",
            vec!["service".into(), "env".into()],
            "deploy_cli",
        )
        .with_duration_ms(1_000)
        .with_contract(
            TaskContract::new()
                .with_precondition(
                    "unit_ok",
                    ConditionExpr::bool_true("verified.?service.unit"),
                )
                .with_precondition("sec_ok", ConditionExpr::bool_true("verified.?service.sec"))
                .with_effect(EffectOp::set_text("deployed.?service.env", "?env"))
                .with_postcondition(
                    "env_matches",
                    ConditionExpr::TextEquals {
                        key_template: "deployed.?service.env".into(),
                        expected_template: "?env".into(),
                    },
                ),
        );

        domain.register_primitive(fast_build).unwrap();
        domain.register_primitive(clean_build).unwrap();
        domain.register_primitive(run_unit_suite).unwrap();
        domain.register_primitive(run_sec_audit).unwrap();
        domain.register_primitive(publish_release).unwrap();

        // Compound 1: compile_service(?service) with preferred fast path + fallback clean path
        domain
            .register_compound(CompoundTask::new(
                "compile_service",
                1,
                "Compile service binary",
            ))
            .unwrap();

        let m_fast = DecompositionMethod::new(
            "m_compile_fast",
            "compile_service",
            vec!["service".into()],
        )
        .with_preference(200)
        .with_total_order_subtasks(vec![SubtaskSpec::new(
            "build",
            TaskSignature::ground("fast_cached_build", &["?service"]),
        )]);

        let m_clean = DecompositionMethod::new(
            "m_compile_clean",
            "compile_service",
            vec!["service".into()],
        )
        .with_preference(100)
        .with_total_order_subtasks(vec![SubtaskSpec::new(
            "build",
            TaskSignature::ground("clean_full_build", &["?service"]),
        )]);

        domain.register_method(m_fast).unwrap();
        domain.register_method(m_clean).unwrap();

        // Compound 2: ship_service(?service, ?env) with partial-order parallel verification!
        domain
            .register_compound(CompoundTask::new(
                "ship_service",
                2,
                "Build, verify in parallel, and ship service",
            ))
            .unwrap();

        let m_ship = DecompositionMethod::new(
            "m_ship_standard",
            "ship_service",
            vec!["service".into(), "env".into()],
        )
        .with_partial_order_subtasks(
            vec![
                SubtaskSpec::new(
                    "compile",
                    TaskSignature::ground("compile_service", &["?service"]),
                ),
                SubtaskSpec::new(
                    "unit",
                    TaskSignature::ground("run_unit_suite", &["?service"]),
                ),
                SubtaskSpec::new("sec", TaskSignature::ground("run_sec_audit", &["?service"])),
                SubtaskSpec::new(
                    "publish",
                    TaskSignature::ground("publish_release", &["?service", "?env"]),
                ),
            ],
            vec![
                OrderingConstraint::new("compile", "unit"),
                OrderingConstraint::new("compile", "sec"),
                OrderingConstraint::new("unit", "publish"),
                OrderingConstraint::new("sec", "publish"),
            ],
        );
        domain.register_method(m_ship).unwrap();
        domain
    }

    #[test]
    fn world_state_checkpoint_diff_and_template_substitution() {
        let mut state = WorldState::new();
        state.set("repo.branch", "main");
        state.set("tests.passed", 12i64);
        let snap = state.checkpoint("baseline");
        let fp1 = state.fingerprint();

        state.set("repo.branch", "swarm/t11");
        state.add_numeric("tests.passed", 5.0);
        state.insert_into_set("tags", "verified");

        let mut baseline_copy = WorldState::new();
        baseline_copy.restore_snapshot(&snap);
        let diff = baseline_copy.diff_to(&state);
        assert_eq!(diff.added.len(), 1);
        assert_eq!(diff.modified.len(), 2);

        assert!(state.rollback_to_label("baseline"));
        assert_eq!(state.fingerprint(), fp1);

        let mut bindings = VariableBindings::new();
        assert!(bindings.bind("svc", "gateway"));
        assert_eq!(
            bindings
                .substitute_template("artifact.?svc.status/${svc}")
                .unwrap(),
            "artifact.gateway.status/gateway"
        );
    }

    #[test]
    fn htn_backtracks_to_fallback_method_and_computes_critical_path() {
        let domain = build_release_engineering_domain();
        let quota = ResourceQuota::new()
            .with_capacity(ResourceKind::WorkerSlot, 2)
            .with_capacity(ResourceKind::ShellSubprocess, 2);
        let engine = HtnPlannerEngine::new(domain, DecomposerConfig::default(), quota);

        // Cold cache: `m_compile_fast` fails precondition and planner must backtrack to `m_compile_clean`.
        let mut world = WorldState::new();
        let goal = GoalSpec::new(
            "g-01",
            "Ship Core Service",
            "Compile, verify, and deploy core service to prod",
            TaskSignature::ground("ship_service", &["core", "prod"]),
        )
        .with_deadline_ms(12_000);

        let (tree, mut dag, cpm) = engine.compile_goal_plan(&goal, &world).unwrap();
        assert_eq!(tree.backtracks_used, 1);
        assert_eq!(dag.len(), 4);

        // Makespan: clean_full_build (5000) + max(unit 3000, sec 2000) + publish (1000) = 9000 ms!
        assert_eq!(cpm.unconstrained_makespan_ms, 9_000);
        assert_eq!(cpm.resource_leveled_makespan_ms, 9_000);
        assert_eq!(cpm.critical_chain.len(), 3);
        assert!(!cpm.deadline_at_risk);

        // Verify sec_audit has 1000ms of float while unit_suite has 0ms float!
        let sec_node = dag
            .nodes()
            .values()
            .find(|n| n.operator_name == "run_sec_audit")
            .unwrap()
            .node_id
            .clone();
        assert_eq!(cpm.metrics_by_node[&sec_node].total_float_ms, 1_000);
        assert!(!cpm.metrics_by_node[&sec_node].is_critical);

        // Execute step 1 (clean_full_build), unlocking BOTH parallel verification tasks!
        let (_, batch1) = engine.next_dispatch_batch(&dag, Some(12_000)).unwrap();
        assert_eq!(batch1.selected_node_ids.len(), 1);
        let build_id = batch1.selected_node_ids[0].clone();
        dag.mark_running(&build_id, &world).unwrap();
        let newly_ready = dag.mark_succeeded(&build_id, 4_800, &mut world).unwrap();
        assert_eq!(newly_ready.len(), 2);

        // Under 2 ShellSubprocess slots, both unit and sec tasks dispatch concurrently.
        let (cpm2, batch2) = engine.next_dispatch_batch(&dag, Some(7_200)).unwrap();
        assert_eq!(batch2.selected_node_ids.len(), 2);
        let mermaid = HtnPlanInspector::render_mermaid(&dag, &cpm2);
        assert!(mermaid.contains("flowchart LR"));

        // Finish remaining tasks and verify AcceptanceSuite passes!
        for vid in &batch2.selected_node_ids {
            dag.mark_running(vid, &world).unwrap();
            dag.mark_succeeded(vid, 2_100, &mut world).unwrap();
        }
        let (_, batch3) = engine.next_dispatch_batch(&dag, Some(5_000)).unwrap();
        assert_eq!(batch3.selected_node_ids.len(), 1);
        let pub_id = &batch3.selected_node_ids[0];
        dag.mark_running(pub_id, &world).unwrap();
        dag.mark_succeeded(pub_id, 900, &mut world).unwrap();
        assert!(dag.is_all_completed());

        let mut suite = AcceptanceSuite::new("g-01");
        suite.add_criterion(AcceptanceCriterion::mandatory(
            "ac-prod",
            "Deployed to prod",
            ConditionExpr::TextEquals {
                key_template: "deployed.core.env".into(),
                expected_template: "prod".into(),
            },
        ));
        let (ac_report, score) = suite.evaluate(&world, &VariableBindings::new()).unwrap();
        assert!(ac_report.passed);
        assert!((score - 1.0).abs() < 1e-9);
    }

    #[test]
    fn dag_detects_cycles_and_resolves_causal_clobber_threats() {
        let mut dag = DynamicTaskDag::new();
        let prod_op = PrimitiveOperator::new("lock_db", vec![], "db_ctl").with_contract(
            TaskContract::new().with_effect(EffectOp::set_bool("db.locked", true)),
        );
        let cons_op = PrimitiveOperator::new("migrate_db", vec![], "db_ctl").with_contract(
            TaskContract::new().with_precondition(
                "must_be_locked",
                ConditionExpr::bool_true("db.locked"),
            ),
        );
        let clobber_op = PrimitiveOperator::new("unlock_cleanup", vec![], "db_ctl")
            .with_contract(TaskContract::new().with_effect(EffectOp::set_bool("db.locked", false)));

        dag.add_node(DagNode::from_primitive(
            "n1".into(),
            None,
            TaskSignature::ground("lock_db", &[]),
            VariableBindings::new(),
            &prod_op,
            false,
        ))
        .unwrap();
        dag.add_node(DagNode::from_primitive(
            "n2".into(),
            None,
            TaskSignature::ground("migrate_db", &[]),
            VariableBindings::new(),
            &cons_op,
            false,
        ))
        .unwrap();
        dag.add_node(DagNode::from_primitive(
            "n3".into(),
            None,
            TaskSignature::ground("unlock_cleanup", &[]),
            VariableBindings::new(),
            &clobber_op,
            false,
        ))
        .unwrap();

        dag.add_dependency("n1", "n2").unwrap();
        assert!(matches!(
            dag.add_dependency("n2", "n1"),
            Err(AutonomyError::DagCycleDetected { .. })
        ));

        dag.add_causal_link(CausalLink {
            producer_id: "n1".into(),
            consumer_id: "n2".into(),
            fluent_key: FluentKey::new("db.locked"),
            condition_label: "must_be_locked".into(),
            protected_expr: ConditionExpr::bool_true("db.locked"),
        });

        let threats = dag.detect_causal_threats().unwrap();
        assert_eq!(threats.len(), 1);
        assert_eq!(threats[0].clobberer_id, "n3");

        let resolutions = dag.resolve_causal_threats().unwrap();
        assert_eq!(resolutions.len(), 1);
        assert!(dag.can_reach("n2", "n3"));
        assert!(dag.detect_causal_threats().unwrap().is_empty());
    }
}
