pub mod beam_bfs;
pub mod counterfactual;
pub mod deliberator;
pub mod error_signature;
pub mod evaluators;
pub mod experiment_design;
pub mod hypothesis;
pub mod mcts;
pub mod plan_bridge;
pub mod puct_policy;
pub mod reflexion;
pub mod rollout_policy;
pub mod search_diagnostics;
pub mod thought_tree;

pub use beam_bfs::{
    BeamSearchConfig, CandidateExpansion, ToTSearchMode, ToTSearchResult, TreeOfThoughtsExplorer,
    jaccard_similarity,
};
pub use counterfactual::{CounterfactualAnalyzer, DivergenceAnalysis, StepAttribution};
pub use deliberator::{DeliberationBackend, DeliberationOutcome, DeliberativeReasoner};
pub use error_signature::{ErrorCategory, ErrorSignature, ErrorSignatureExtractor};
pub use evaluators::{
    ConsensusVoteEvaluator, EvaluatorWeights, HeuristicValueEvaluator, ThoughtScoreCard,
};
pub use experiment_design::{CandidateExperiment, ExperimentDesigner, ExperimentUtilityScore};
pub use hypothesis::{
    EvidenceRecord, Hypothesis, HypothesisConvergenceReport, HypothesisLedger, HypothesisStatus,
    PredictionPolarity, TestablePrediction,
};
pub use mcts::{
    MctsActionVisit, MctsBackpropMode, MctsConfig, MctsEngine, MctsSearchResult,
};
pub use plan_bridge::{HtnReasoningBridge, PlanIntervention, ReasoningBridgeConfig};
pub use puct_policy::{MctsSelectionRule, PuctPolicy, SelectionPolicyConfig};
pub use reflexion::{ReflexionConfig, ReflexionLesson, ReflexionMatch, ReflexionMemory};
pub use rollout_policy::{DomainRolloutSimulator, RolloutConfig, RolloutOutcome, RolloutStep};
pub use search_diagnostics::{
    DepthFrontierProfile, SearchDiagnosticsReport, ThoughtSearchProfiler,
};
pub use thought_tree::{
    ReasoningActionProposal, ThoughtNode, ThoughtNodeId, ThoughtStatus, ThoughtTree,
    ThoughtTreeStats, TranspositionEntry,
};

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autonomy_loop::htn::{
        AcceptanceCriterion, AcceptanceSuite, CompoundTask, ConditionExpr, DecomposerConfig,
        DecompositionMethod, EffectOp, HtnDomain, HtnGoalPlanner, OrderingConstraint,
        PrimitiveOperator, ReplanConfig, RepairStrategy, ResourceQuota, SubtaskSpec, TaskContract,
        TaskSignature, TodoItem, TodoLedger, TodoPriority, TodoState, WorldState,
    };
    use crate::autonomy_loop::{EnvironmentFeedback, ExecutionStatus, GoalSpec};

    fn build_replan_and_tot_domain() -> HtnDomain {
        let mut domain = HtnDomain::new("adaptive_patch_domain");

        let direct_migrate = PrimitiveOperator::new(
            "direct_online_migrate",
            vec!["db".into()],
            "sql_migrate_online",
        )
        .with_duration_ms(1_000)
        .with_cost(8)
        .with_max_retries(0)
        .with_contract(
            TaskContract::new()
                .with_precondition(
                    "online_allowed",
                    ConditionExpr::bool_false("db.?db.lock_contention"),
                )
                .with_effect(EffectOp::set_bool("db.?db.migrated", true))
                .with_postcondition("is_migrated", ConditionExpr::bool_true("db.?db.migrated")),
        );

        let drain_traffic = PrimitiveOperator::new(
            "drain_db_traffic",
            vec!["db".into()],
            "proxy_drain",
        )
        .with_duration_ms(1_200)
        .with_cost(12)
        .with_contract(
            TaskContract::new()
                .with_effect(EffectOp::set_bool("db.?db.drained", true))
                .with_effect(EffectOp::set_bool("db.?db.lock_contention", false)),
        );

        let offline_migrate = PrimitiveOperator::new(
            "offline_safe_migrate",
            vec!["db".into()],
            "sql_migrate_offline",
        )
        .with_duration_ms(2_000)
        .with_cost(15)
        .with_contract(
            TaskContract::new()
                .with_precondition("must_drain", ConditionExpr::bool_true("db.?db.drained"))
                .with_effect(EffectOp::set_bool("db.?db.migrated", true)),
        );

        let verify_schema = PrimitiveOperator::new(
            "verify_schema_checksum",
            vec!["db".into()],
            "schema_check",
        )
        .with_duration_ms(800)
        .with_cost(5)
        .with_contract(
            TaskContract::new()
                .with_precondition("needs_mig", ConditionExpr::bool_true("db.?db.migrated"))
                .with_effect(EffectOp::set_bool("db.?db.verified", true)),
        );

        domain.register_primitive(direct_migrate).unwrap();
        domain.register_primitive(drain_traffic).unwrap();
        domain.register_primitive(offline_migrate).unwrap();
        domain.register_primitive(verify_schema).unwrap();

        domain
            .register_compound(CompoundTask::new("upgrade_schema", 1, "Upgrade DB schema"))
            .unwrap();
        domain
            .register_method(
                DecompositionMethod::new("m_online_fast", "upgrade_schema", vec!["db".into()])
                    .with_preference(200)
                    .with_total_order_subtasks(vec![SubtaskSpec::new(
                        "mig",
                        TaskSignature::ground("direct_online_migrate", &["?db"]),
                    )]),
            )
            .unwrap();
        domain
            .register_method(
                DecompositionMethod::new("m_offline_drain", "upgrade_schema", vec!["db".into()])
                    .with_preference(100)
                    .with_total_order_subtasks(vec![
                        SubtaskSpec::new("drain", TaskSignature::ground("drain_db_traffic", &["?db"])),
                        SubtaskSpec::new(
                            "mig",
                            TaskSignature::ground("offline_safe_migrate", &["?db"]),
                        ),
                    ]),
            )
            .unwrap();

        domain
            .register_compound(CompoundTask::new(
                "rollout_db_release",
                1,
                "Upgrade and verify DB schema",
            ))
            .unwrap();
        domain
            .register_method(
                DecompositionMethod::new(
                    "m_rollout_db",
                    "rollout_db_release",
                    vec!["db".into()],
                )
                .with_partial_order_subtasks(
                    vec![
                        SubtaskSpec::new(
                            "upgrade",
                            TaskSignature::ground("upgrade_schema", &["?db"]),
                        ),
                        SubtaskSpec::new(
                            "verify",
                            TaskSignature::ground("verify_schema_checksum", &["?db"]),
                        ),
                    ],
                    vec![OrderingConstraint::new("upgrade", "verify")],
                ),
            )
            .unwrap();

        domain
    }

    #[test]
    fn dynamic_replanner_swaps_local_method_and_syncs_todo_ledger() {
        let domain = build_replan_and_tot_domain();
        let mut suite = AcceptanceSuite::new("g-db");
        suite.add_criterion(AcceptanceCriterion::mandatory(
            "ac-verified",
            "Database schema migrated and checksum verified",
            ConditionExpr::bool_true("db.orders.verified"),
        ));

        let goal = GoalSpec::new(
            "g-db",
            "Upgrade Orders DB",
            "Migrate and verify orders schema safely",
            TaskSignature::ground("rollout_db_release", &["orders"]),
        );

        let mut planner = HtnGoalPlanner::initialize(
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

        // Initially selects `m_online_fast` (2 DAG tasks: direct_online_migrate -> verify_schema_checksum).
        assert_eq!(planner.dag.len(), 2);
        let (_, batch1) = planner.next_dispatch().unwrap();
        let first_node = batch1.selected_node_ids[0].clone();
        planner
            .start_tasks(std::slice::from_ref(&first_node), 1_100)
            .unwrap();

        // Simulate unexpected lock contention failure at runtime!
        let feedback = EnvironmentFeedback::failure(
            &first_node,
            ExecutionStatus::HardFailure,
            "table lock contention timeout",
            950,
            2_050,
        )
        .with_observed_fact("db.orders.lock_contention", true);

        let decision = planner.observe_and_replan(&feedback).unwrap();
        assert!(matches!(
            decision.strategy,
            RepairStrategy::LocalSubtreeSwap {
                ref abandoned_method_id,
                ref replacement_method_id,
                ..
            } if abandoned_method_id == "m_online_fast" && replacement_method_id == "m_offline_drain"
        ));

        // Execute the newly spliced drain -> offline_migrate -> verify_schema_checksum chain!
        for tick in 0..3 {
            let (_, batch) = planner.next_dispatch().unwrap();
            assert_eq!(batch.selected_node_ids.len(), 1);
            let nid = batch.selected_node_ids[0].clone();
            let now = 3_000 + (tick * 1_000);
            planner.start_tasks(std::slice::from_ref(&nid), now).unwrap();
            let ok_fb = EnvironmentFeedback::success(&nid, 500, now + 500);
            let rep = planner.observe_and_replan(&ok_fb).unwrap();
            assert_eq!(rep.strategy, RepairStrategy::NoActionNeeded);
        }

        let (done, ac_report, stats) = planner.verify_goal_completion().unwrap();
        assert!(done);
        assert!(ac_report.passed);
        assert!(stats.weighted_progress_pct >= 99.9);
    }

    #[test]
    fn todo_ledger_enforces_evidence_gate_and_markdown_roundtrip() {
        let mut ledger = TodoLedger::new("g-42", "Release Checklist");
        ledger
            .add_item(TodoItem::new("phase1", "Core Build & Gate", TodoPriority::Critical, 100))
            .unwrap();
        ledger
            .add_item(
                TodoItem::new("step1", "Run integration suite", TodoPriority::Critical, 100)
                    .with_parent("phase1")
                    .requiring_evidence(),
            )
            .unwrap();

        ledger
            .transition("step1", TodoState::InProgress, "started tests", 200)
            .unwrap();
        // Parent automatically rolled up to InProgress!
        assert_eq!(ledger.get("phase1").unwrap().state, TodoState::InProgress);

        // Cannot complete `step1` without attaching required evidence!
        assert!(ledger
            .transition("step1", TodoState::Completed, "try finish early", 300)
            .is_err());

        ledger
            .attach_evidence(
                "step1",
                crate::autonomy_loop::htn::EvidenceItem::new(
                    "cargo_test",
                    "log://run-99",
                    "42 passed, 0 failed",
                    350,
                ),
            )
            .unwrap();
        ledger
            .transition("step1", TodoState::Verifying, "checking logs", 360)
            .unwrap();
        ledger
            .transition("step1", TodoState::Completed, "verified clean", 400)
            .unwrap();
        assert_eq!(ledger.get("phase1").unwrap().state, TodoState::Completed);

        let md = ledger.render_markdown();
        let parsed = TodoLedger::parse_markdown(&md, 500).unwrap();
        assert_eq!(parsed.goal_id, "g-42");
        assert_eq!(parsed.len(), 2);
        assert_eq!(parsed.get("phase1").unwrap().children_ids, vec!["step1"]);
        assert_eq!(parsed.get("step1").unwrap().state, TodoState::Completed);
    }

    #[test]
    fn tree_of_thoughts_diversity_beam_finds_multi_step_solution() {
        let domain = build_replan_and_tot_domain();
        let mut suite = AcceptanceSuite::new("tot-db");
        suite.add_criterion(AcceptanceCriterion::mandatory(
            "ac-ver",
            "DB verified",
            ConditionExpr::bool_true("db.ledger.verified"),
        ));

        let mut init = WorldState::new();
        init.set("db.ledger.lock_contention", true);

        let mut sim = DomainRolloutSimulator::default()
            .with_param_values("db", vec!["ledger".to_string()]);
        sim.register_operator_for_search("direct_online_migrate");
        sim.register_operator_for_search("drain_db_traffic");
        sim.register_operator_for_search("offline_safe_migrate");
        sim.register_operator_for_search("verify_schema_checksum");

        let evaluator = HeuristicValueEvaluator::default();
        let explorer = TreeOfThoughtsExplorer::new(BeamSearchConfig {
            beam_width: 3,
            max_depth: 5,
            lookahead_rollout_steps: 2,
            ..BeamSearchConfig::default()
        });

        let (tree, result) = explorer
            .search(&domain, &suite, &evaluator, &sim, init)
            .unwrap();
        assert!(result.goal_satisfied);
        assert!(result.winning_plan.len() >= 2);
        assert!(tree.stats().goal_nodes >= 1);

        let (consensus, std_dev) = ConsensusVoteEvaluator::new(true, 0.2)
            .aggregate(&[0.10, 0.82, 0.85, 0.84, 0.99]);
        assert!(consensus > 0.80 && std_dev < 0.05);
    }
}
