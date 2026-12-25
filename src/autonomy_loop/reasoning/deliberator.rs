use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::AcceptanceSuite;
use crate::autonomy_loop::htn::domain::HtnDomain;
use crate::autonomy_loop::htn::world_state::WorldState;
use crate::autonomy_loop::reasoning::beam_bfs::{
    BeamSearchConfig, ToTSearchResult, TreeOfThoughtsExplorer,
};
use crate::autonomy_loop::reasoning::counterfactual::CounterfactualAnalyzer;
use crate::autonomy_loop::reasoning::evaluators::HeuristicValueEvaluator;
use crate::autonomy_loop::reasoning::experiment_design::{
    CandidateExperiment, ExperimentDesigner, ExperimentUtilityScore,
};
use crate::autonomy_loop::reasoning::hypothesis::{
    EvidenceRecord, Hypothesis, HypothesisConvergenceReport, HypothesisLedger,
};
use crate::autonomy_loop::reasoning::mcts::{MctsConfig, MctsEngine, MctsSearchResult};
use crate::autonomy_loop::reasoning::reflexion::{
    ReflexionConfig, ReflexionMatch, ReflexionMemory,
};
use crate::autonomy_loop::reasoning::rollout_policy::DomainRolloutSimulator;
use crate::autonomy_loop::reasoning::search_diagnostics::{
    SearchDiagnosticsReport, ThoughtSearchProfiler,
};
use crate::autonomy_loop::reasoning::thought_tree::{ReasoningActionProposal, ThoughtTree};
use crate::autonomy_loop::AutonomyResult;

/// Strategy choice when `DeliberativeReasoner` resolves an ambiguous or failed planning situation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliberationBackend {
    TreeOfThoughtsBeam,
    MonteCarloTreeSearch,
}

/// Complete output bundle returned by a deliberative MCTS / ToT reasoning pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeliberationOutcome {
    pub backend_used: DeliberationBackend,
    pub goal_reached: bool,
    pub recommended_plan: Vec<ReasoningActionProposal>,
    pub reflexion_constraints_applied: usize,
    pub distilled_lessons_count: usize,
    pub diagnostics: SearchDiagnosticsReport,
    pub mcts_summary: Option<MctsSearchResult>,
    pub tot_summary: Option<ToTSearchResult>,
}

/// High-level Deliberative Reasoning Coordinator integrating Tree-of-Thoughts, MCTS (UCT/PUCT),
/// Scientific Hypothesis-Experiment-Falsification, Reflexion Failure Memory, and Counterfactual Analysis.
#[derive(Debug, Clone)]
pub struct DeliberativeReasoner {
    pub tot_explorer: TreeOfThoughtsExplorer,
    pub mcts_engine: MctsEngine,
    pub evaluator: HeuristicValueEvaluator,
    pub hypothesis_ledger: HypothesisLedger,
    pub experiment_designer: ExperimentDesigner,
    pub reflexion_memory: ReflexionMemory,
    pub auto_distill_counterfactuals: bool,
}

impl Default for DeliberativeReasoner {
    fn default() -> Self {
        Self::new(
            BeamSearchConfig::default(),
            MctsConfig::default(),
            HeuristicValueEvaluator::default(),
            ReflexionConfig::default(),
        )
    }
}

impl DeliberativeReasoner {
    pub fn new(
        beam_cfg: BeamSearchConfig,
        mcts_cfg: MctsConfig,
        evaluator: HeuristicValueEvaluator,
        reflexion_cfg: ReflexionConfig,
    ) -> Self {
        Self {
            tot_explorer: TreeOfThoughtsExplorer::new(beam_cfg),
            mcts_engine: MctsEngine::new(mcts_cfg),
            evaluator,
            hypothesis_ledger: HypothesisLedger::default(),
            experiment_designer: ExperimentDesigner::default(),
            reflexion_memory: ReflexionMemory::new(reflexion_cfg),
            auto_distill_counterfactuals: true,
        }
    }

    /// Injects learned Reflexion constraints into a working copy of `self.evaluator`, executes either
    /// `TreeOfThoughtsBeam` or `MonteCarloTreeSearch`, profiles the resulting `ThoughtTree`, and
    /// optionally distills counterfactual lessons from dead-end sibling branches.
    #[allow(clippy::too_many_arguments)]
    pub fn deliberate(
        &mut self,
        backend: DeliberationBackend,
        domain: &HtnDomain,
        goal_suite: &AcceptanceSuite,
        simulator: &DomainRolloutSimulator,
        current_state: WorldState,
        task_context: &str,
        now_ms: u64,
    ) -> AutonomyResult<(ThoughtTree, DeliberationOutcome)> {
        let mut constrained_eval = self.evaluator.clone();
        let applied = self
            .reflexion_memory
            .apply_constraints_to_evaluator(&mut constrained_eval, 0.45);

        let (tree, goal_reached, plan, mcts_summary, tot_summary) = match backend {
            DeliberationBackend::TreeOfThoughtsBeam => {
                let (t, res) = self.tot_explorer.search(
                    domain,
                    goal_suite,
                    &constrained_eval,
                    simulator,
                    current_state,
                )?;
                let ok = res.goal_satisfied;
                let p = res.winning_plan.clone();
                (t, ok, p, None, Some(res))
            }
            DeliberationBackend::MonteCarloTreeSearch => {
                let (t, res) = self.mcts_engine.search(
                    domain,
                    goal_suite,
                    &constrained_eval,
                    simulator,
                    current_state,
                )?;
                let ok = res.goal_found;
                let p = res.principal_variation.clone();
                (t, ok, p, Some(res), None)
            }
        };

        let distilled_lessons_count = if self.auto_distill_counterfactuals {
            CounterfactualAnalyzer::distill_counterfactual_lessons(
                &tree,
                &mut self.reflexion_memory,
                task_context,
                0.30,
                now_ms,
            )?
            .len()
        } else {
            0
        };

        let diagnostics = ThoughtSearchProfiler::analyze(&tree);

        Ok((
            tree,
            DeliberationOutcome {
                backend_used: backend,
                goal_reached,
                recommended_plan: plan,
                reflexion_constraints_applied: applied,
                distilled_lessons_count,
                diagnostics,
                mcts_summary,
                tot_summary,
            },
        ))
    }

    /// Registers a root-cause hypothesis in the active scientific debugging ledger.
    pub fn add_hypothesis(&mut self, hypothesis: Hypothesis) -> AutonomyResult<()> {
        self.hypothesis_ledger.register_hypothesis(hypothesis)
    }

    /// Selects the highest-information-gain diagnostic experiment to run next.
    pub fn recommend_next_experiment(
        &self,
        candidates: &[CandidateExperiment],
    ) -> Option<ExperimentUtilityScore> {
        self.experiment_designer
            .rank_experiments(&self.hypothesis_ledger, candidates)
            .into_iter()
            .next()
    }

    /// Records an experimental observation and checks whether root-cause belief has converged.
    pub fn ingest_experiment_observation(
        &mut self,
        evidence_id: impl Into<String>,
        experiment_id: impl Into<String>,
        observable_id: impl Into<String>,
        observed_true: bool,
        summary: impl Into<String>,
        now_ms: u64,
    ) -> (EvidenceRecord, HypothesisConvergenceReport) {
        let rec = self.hypothesis_ledger.record_observation(
            evidence_id,
            experiment_id,
            observable_id,
            observed_true,
            summary,
            now_ms,
        );
        let conv = self.hypothesis_ledger.convergence_report();
        (rec, conv)
    }

    /// Records a runtime error into `ReflexionMemory` and returns matching historical guidance.
    pub fn reflect_on_error(
        &mut self,
        raw_error: &str,
        failed_operator: &str,
        task_context: &str,
        inferred_root_cause: &str,
        corrective_directive: &str,
        avoided_tag: Option<String>,
        now_ms: u64,
    ) -> (String, Vec<ReflexionMatch>) {
        let prior_matches =
            self.reflexion_memory
                .retrieve_relevant(raw_error, Some(failed_operator), now_ms, 3);
        let lesson_id = self.reflexion_memory.record_failure_reflection(
            raw_error,
            failed_operator,
            task_context,
            inferred_root_cause,
            corrective_directive,
            avoided_tag,
            None,
            now_ms,
        );
        (lesson_id, prior_matches)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autonomy_loop::htn::{
        AcceptanceCriterion, AcceptanceSuite, CompoundTask, ConditionExpr, DecomposerConfig,
        DecompositionMethod, EffectOp, HtnDomain, HtnGoalPlanner, PrimitiveOperator, ReplanConfig,
        ResourceQuota, SubtaskSpec, TaskContract, TaskSignature, WorldState,
    };
    use crate::autonomy_loop::reasoning::error_signature::{
        ErrorCategory, ErrorSignatureExtractor,
    };
    use crate::autonomy_loop::reasoning::hypothesis::{HypothesisStatus, TestablePrediction};
    use crate::autonomy_loop::reasoning::plan_bridge::{
        HtnReasoningBridge, PlanIntervention, ReasoningBridgeConfig,
    };
    use crate::autonomy_loop::reasoning::puct_policy::{MctsSelectionRule, SelectionPolicyConfig};
    use crate::autonomy_loop::{EnvironmentFeedback, ExecutionStatus, GoalSpec};

    fn build_mcts_recovery_domain() -> HtnDomain {
        let mut domain = HtnDomain::new("mcts_recovery");

        // Primary HTN operator that fails when `tls.cert.expired == true`
        let standard_handshake = PrimitiveOperator::new(
            "standard_tls_connect",
            vec!["endpoint".into()],
            "tls_client",
        )
        .with_cost(5)
        .with_max_retries(0)
        .with_contract(
            TaskContract::new()
                .with_precondition(
                    "cert_valid",
                    ConditionExpr::bool_false("tls.?endpoint.expired"),
                )
                .with_effect(EffectOp::set_bool("conn.?endpoint.established", true)),
        );

        // Unlinked recovery primitives that MCTS discovers without needing a pre-authored HTN method!
        let rotate_cert =
            PrimitiveOperator::new("rotate_tls_cert", vec!["endpoint".into()], "acme_renew")
                .with_cost(12)
                .with_contract(
                    TaskContract::new()
                        .with_precondition(
                            "is_expired",
                            ConditionExpr::bool_true("tls.?endpoint.expired"),
                        )
                        .with_effect(EffectOp::set_bool("tls.?endpoint.expired", false))
                        .with_effect(EffectOp::set_bool("tls.?endpoint.rotated", true)),
                );

        let reload_trust_store = PrimitiveOperator::new(
            "reload_trust_store",
            vec!["endpoint".into()],
            "cert_reload",
        )
        .with_cost(8)
        .with_contract(
            TaskContract::new()
                .with_precondition(
                    "was_rotated",
                    ConditionExpr::bool_true("tls.?endpoint.rotated"),
                )
                .with_effect(EffectOp::set_bool("tls.?endpoint.reloaded", true)),
        );

        let verified_connect = PrimitiveOperator::new(
            "verified_mtls_connect",
            vec!["endpoint".into()],
            "mtls_client",
        )
        .with_cost(6)
        .with_contract(
            TaskContract::new()
                .with_precondition(
                    "store_reloaded",
                    ConditionExpr::bool_true("tls.?endpoint.reloaded"),
                )
                .with_effect(EffectOp::set_bool("conn.?endpoint.established", true)),
        );

        // Dead-end distractor primitive to verify counterfactual distillation!
        let unsafe_plaintext = PrimitiveOperator::new(
            "attempt_plaintext_ping",
            vec!["endpoint".into()],
            "raw_tcp",
        )
        .with_cost(4)
        .with_contract(
            TaskContract::new().with_effect(EffectOp::set_bool("ping.?endpoint.sent", true)),
        );

        domain.register_primitive(standard_handshake).unwrap();
        domain.register_primitive(rotate_cert).unwrap();
        domain.register_primitive(reload_trust_store).unwrap();
        domain.register_primitive(verified_connect).unwrap();
        domain.register_primitive(unsafe_plaintext).unwrap();

        // Notice the compound task ONLY knows `standard_tls_connect` — so when `tls.api.expired` is
        // discovered at runtime, HTN replanning alone blocks, and `HtnReasoningBridge` must rescue it via MCTS!
        domain
            .register_compound(CompoundTask::new("connect_api", 1, "Connect to API"))
            .unwrap();
        domain
            .register_method(
                DecompositionMethod::new("m_only_standard", "connect_api", vec!["endpoint".into()])
                    .with_total_order_subtasks(vec![SubtaskSpec::new(
                        "conn",
                        TaskSignature::ground("standard_tls_connect", &["?endpoint"]),
                    )]),
            )
            .unwrap();

        domain
    }

    #[test]
    fn mcts_puct_and_uct_find_recovery_chain_and_distill_counterfactuals() {
        let domain = build_mcts_recovery_domain();
        let mut suite = AcceptanceSuite::new("mcts-tls");
        suite.add_criterion(AcceptanceCriterion::mandatory(
            "ac-conn",
            "API connection established",
            ConditionExpr::bool_true("conn.api.established"),
        ));

        let mut start = WorldState::new();
        start.set("tls.api.expired", true);

        let mut sim = DomainRolloutSimulator::default()
            .with_param_values("endpoint", vec!["api".to_string()]);
        for op in [
            "standard_tls_connect",
            "rotate_tls_cert",
            "reload_trust_store",
            "verified_mtls_connect",
            "attempt_plaintext_ping",
        ] {
            sim.register_operator_for_search(op);
        }

        let mut reasoner = DeliberativeReasoner::new(
            BeamSearchConfig::default(),
            MctsConfig {
                iterations: 48,
                parallel_batch_size: 3,
                selection: SelectionPolicyConfig {
                    rule: MctsSelectionRule::Puct,
                    ..SelectionPolicyConfig::default()
                },
                ..MctsConfig::default()
            },
            HeuristicValueEvaluator::default(),
            ReflexionConfig::default(),
        );

        let (_tree, outcome) = reasoner
            .deliberate(
                DeliberationBackend::MonteCarloTreeSearch,
                &domain,
                &suite,
                &sim,
                start.clone(),
                "TLS Recovery",
                10_000,
            )
            .unwrap();

        assert!(outcome.goal_reached);
        assert!(outcome.recommended_plan.len() >= 2);
        let summary = outcome.mcts_summary.unwrap();
        assert!(summary.root_visits > 0);

        // Verify UCT rule also solves it cleanly.
        reasoner.mcts_engine = MctsEngine::new(MctsConfig {
            iterations: 40,
            selection: SelectionPolicyConfig {
                rule: MctsSelectionRule::Uct,
                ..SelectionPolicyConfig::default()
            },
            ..MctsConfig::default()
        });
        let (_tree_uct, outcome_uct) = reasoner
            .deliberate(
                DeliberationBackend::MonteCarloTreeSearch,
                &domain,
                &suite,
                &sim,
                start,
                "TLS Recovery UCT",
                11_000,
            )
            .unwrap();
        assert!(outcome_uct.goal_reached);
    }

    #[test]
    fn scientific_hypothesis_falsification_and_mutual_info_experiment_design() {
        let mut reasoner = DeliberativeReasoner::default();

        let h_dns = Hypothesis::new("h_dns", "DNS Misconfiguration", "Stale DNS record", 0.34)
            .with_prediction(TestablePrediction::must_hold(
                "dns_nxdomain",
                "DNS lookup fails with NXDOMAIN",
                ConditionExpr::bool_true("probe.dns_nxdomain"),
            ))
            .with_prediction(TestablePrediction::must_not_hold(
                "cert_expired",
                "TLS certificate should not be expired",
                ConditionExpr::bool_true("tls.api.expired"),
            ));

        let h_tls = Hypothesis::new("h_tls", "Expired Leaf Cert", "TLS cert past notAfter", 0.33)
            .with_prediction(TestablePrediction::must_not_hold(
                "dns_nxdomain",
                "DNS resolves normally",
                ConditionExpr::bool_true("probe.dns_nxdomain"),
            ))
            .with_prediction(TestablePrediction::must_hold(
                "cert_expired",
                "TLS leaf cert expired",
                ConditionExpr::bool_true("tls.api.expired"),
            ));

        let h_quota = Hypothesis::new("h_quota", "Rate Limit 429", "Upstream quota hit", 0.33)
            .with_prediction(TestablePrediction::must_not_hold(
                "dns_nxdomain",
                "DNS resolves normally",
                ConditionExpr::bool_true("probe.dns_nxdomain"),
            ))
            .with_prediction(TestablePrediction::must_not_hold(
                "cert_expired",
                "TLS handshake succeeds before HTTP 429",
                ConditionExpr::bool_true("tls.api.expired"),
            ));

        reasoner.add_hypothesis(h_dns).unwrap();
        reasoner.add_hypothesis(h_tls).unwrap();
        reasoner.add_hypothesis(h_quota).unwrap();

        let probes = reasoner
            .experiment_designer
            .synthesize_probes_from_ledger(&reasoner.hypothesis_ledger, 1.0);
        let best_exp = reasoner.recommend_next_experiment(&probes).unwrap();
        assert!(best_exp.expected_info_gain_bits > 0.80);
        assert!(best_exp.expected_falsified_mass > 0.30);

        // Observing `cert_expired = true` strictly falsifies BOTH `h_dns` and `h_quota` via Popperian MustNotHold!
        let (ev, conv) = reasoner.ingest_experiment_observation(
            "ev-1",
            "probe_cert_expired",
            "cert_expired",
            true,
            "x509 certificate expired 2h ago",
            5_000,
        );
        assert_eq!(ev.falsified_hypotheses.len(), 2);
        assert!(conv.converged);
        assert_eq!(conv.leading_hypothesis_id.as_deref(), Some("h_tls"));
        assert!((conv.leading_posterior - 1.0).abs() < 1e-9);
        assert_eq!(
            reasoner.hypothesis_ledger.get("h_dns").unwrap().status,
            HypothesisStatus::Falsified
        );
        assert_eq!(
            reasoner.hypothesis_ledger.get("h_tls").unwrap().status,
            HypothesisStatus::Confirmed
        );
    }

    #[test]
    fn error_signature_reflexion_and_htn_mcts_bridge_end_to_end() {
        let extractor = ErrorSignatureExtractor::new();
        let err_a = "2026-12-25T11:05:01Z error[E0277]: trait bound not satisfied at /tmp/run_111/src/foo.rs:42:17 (id 123e4567-e89b-12d3-a456-426614174000 ptr 0x7fff99aabbcc)";
        let err_b = "2026-12-25T11:19:59Z error[E0277]: trait bound not satisfied at /tmp/run_999/src/foo.rs:198:3 (id 987e6543-e21b-12d3-a456-426614174999 ptr 0x7fff00112233)";
        let sig_a = extractor.extract(err_a);
        let sig_b = extractor.extract(err_b);
        assert_eq!(sig_a.category, ErrorCategory::CompileTypeOrTrait);
        assert_eq!(sig_a.error_code.as_deref(), Some("E0277"));
        assert_eq!(sig_a.signature_hash, sig_b.signature_hash);

        // Now test HtnReasoningBridge rescuing a blocked HTN planner via MCTS plan splicing!
        let domain = build_mcts_recovery_domain();
        let mut suite = AcceptanceSuite::new("bridge-g1");
        suite.add_criterion(AcceptanceCriterion::mandatory(
            "ac-api",
            "Connected to API",
            ConditionExpr::bool_true("conn.api.established"),
        ));
        let goal = GoalSpec::new(
            "bridge-g1",
            "Establish API Link",
            "Connect reliably even under expired certs",
            TaskSignature::ground("connect_api", &["api"]),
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

        let (_, batch) = planner.next_dispatch().unwrap();
        let first_id = batch.selected_node_ids[0].clone();
        planner.start_tasks(std::slice::from_ref(&first_id), 1_100).unwrap();

        let mut sim = DomainRolloutSimulator::default()
            .with_param_values("endpoint", vec!["api".to_string()]);
        for op in [
            "standard_tls_connect",
            "rotate_tls_cert",
            "reload_trust_store",
            "verified_mtls_connect",
        ] {
            sim.register_operator_for_search(op);
        }

        let mut reasoner = DeliberativeReasoner::default();
        let mut bridge = HtnReasoningBridge::new(ReasoningBridgeConfig::default());

        let fail_fb = EnvironmentFeedback::failure(
            &first_id,
            ExecutionStatus::HardFailure,
            "TLS handshake error: certificate expired at 2026-12-25T09:00:00Z",
            300,
            1_400,
        )
        .with_observed_fact("tls.api.expired", true);

        let intervention = bridge
            .handle_feedback_with_deliberation(&mut planner, &mut reasoner, &sim, &[], &fail_fb)
            .unwrap();

        let PlanIntervention::SplicedDeliberativePlan {
            spliced_node_ids, ..
        } = intervention
        else {
            panic!("expected MCTS deliberative plan splice, got {intervention:?}");
        };
        assert!(!spliced_node_ids.is_empty());
        assert_eq!(reasoner.reflexion_memory.len(), 1);

        // Execute the spliced MCTS recovery steps and verify the goal completes!
        while !planner.dag.is_all_completed() {
            let (_, next_b) = planner.next_dispatch().unwrap();
            let nid = next_b.selected_node_ids[0].clone();
            planner.start_tasks(std::slice::from_ref(&nid), 2_000).unwrap();
            let ok_fb = EnvironmentFeedback::success(&nid, 200, 2_200);
            planner.observe_and_replan(&ok_fb).unwrap();
        }
        let (completed, _, _) = planner.verify_goal_completion().unwrap();
        assert!(completed);
    }
}
