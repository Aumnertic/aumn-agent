use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::dag::{DagNode, DagNodeStatus, DynamicTaskDag};
use crate::autonomy_loop::htn::plan_coordinator::HtnGoalPlanner;
use crate::autonomy_loop::htn::replanner::{ReplanDecision, RepairStrategy};
use crate::autonomy_loop::htn::todo_ledger::{TodoItem, TodoPriority};
use crate::autonomy_loop::reasoning::deliberator::{
    DeliberationBackend, DeliberationOutcome, DeliberativeReasoner,
};
use crate::autonomy_loop::reasoning::experiment_design::CandidateExperiment;
use crate::autonomy_loop::reasoning::hypothesis::HypothesisConvergenceReport;
use crate::autonomy_loop::reasoning::reflexion::ReflexionMatch;
use crate::autonomy_loop::reasoning::rollout_policy::DomainRolloutSimulator;
use crate::autonomy_loop::reasoning::thought_tree::ReasoningActionProposal;
use crate::autonomy_loop::{
    AutonomyError, AutonomyResult, EnvironmentFeedback, ExecutionStatus,
};

/// Configuration governing how `HtnReasoningBridge` escalates HTN failures into MCTS/Reflexion recovery.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReasoningBridgeConfig {
    pub preferred_backend: DeliberationBackend,
    pub trigger_mcts_on_blocked_escalation: bool,
    pub trigger_mcts_after_replan_epoch: usize,
    pub auto_schedule_discriminative_experiment: bool,
    pub max_bridge_splices: usize,
}

impl Default for ReasoningBridgeConfig {
    fn default() -> Self {
        Self {
            preferred_backend: DeliberationBackend::MonteCarloTreeSearch,
            trigger_mcts_on_blocked_escalation: true,
            trigger_mcts_after_replan_epoch: 2,
            auto_schedule_discriminative_experiment: true,
            max_bridge_splices: 6,
        }
    }
}

/// High-level recovery action executed when `HtnReasoningBridge` handles an execution event.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "intervention_kind", rename_all = "snake_case")]
pub enum PlanIntervention {
    /// Standard HTN execution or HTN-level local/full replanning handled the event without MCTS fallback.
    HandledByHtn {
        decision: ReplanDecision,
        matched_reflexions: Vec<ReflexionMatch>,
    },
    /// Active scientific debugging scheduled a high-information-gain diagnostic experiment first.
    ScheduledDiagnosticExperiment {
        experiment_id: String,
        observable_id: String,
        expected_info_gain_bits: f64,
        inserted_dag_node_id: Option<String>,
    },
    /// Deliberative MCTS / Tree-of-Thoughts synthesized a novel primitive sequence spliced into the DAG.
    SplicedDeliberativePlan {
        backend: DeliberationBackend,
        spliced_node_ids: Vec<String>,
        retired_node_ids: Vec<String>,
        matched_reflexions: Vec<ReflexionMatch>,
    },
    /// Neither HTN replanning nor deliberative MCTS search found a valid path to satisfy goal contracts.
    UnrecoverableEscalation {
        reason: String,
        verbal_guidance: String,
        hypothesis_status: HypothesisConvergenceReport,
    },
}

/// Closed-loop coordinator bridging `HtnGoalPlanner` with `DeliberativeReasoner` (MCTS, ToT,
/// Scientific Hypothesis-Falsification, and Reflexion Verbal-Reinforcement Memory).
#[derive(Debug, Clone)]
pub struct HtnReasoningBridge {
    pub config: ReasoningBridgeConfig,
    pub splices_performed: usize,
    splice_id_counter: usize,
}

impl Default for HtnReasoningBridge {
    fn default() -> Self {
        Self::new(ReasoningBridgeConfig::default())
    }
}

impl HtnReasoningBridge {
    pub fn new(config: ReasoningBridgeConfig) -> Self {
        Self {
            config,
            splices_performed: 0,
            splice_id_counter: 5_000,
        }
    }

    /// Processes runtime `feedback` through `planner`, enriches `reasoner.reflexion_memory` on failure,
    /// schedules discriminative experiments if competing hypotheses remain unconverged, and escalates
    /// to MCTS / Tree-of-Thoughts plan synthesis when HTN methods block or exhaust local swaps.
    pub fn handle_feedback_with_deliberation(
        &mut self,
        planner: &mut HtnGoalPlanner,
        reasoner: &mut DeliberativeReasoner,
        simulator: &DomainRolloutSimulator,
        candidate_experiments: &[CandidateExperiment],
        feedback: &EnvironmentFeedback,
    ) -> AutonomyResult<PlanIntervention> {
        let failed_operator = planner
            .dag
            .get_node(&feedback.node_id)
            .map_or_else(|| "unknown_op".to_string(), |n| n.operator_name.clone());
        let avoided_tag = planner
            .dag
            .get_node(&feedback.node_id)
            .map(|n| n.tool_binding.clone());

        // 1. If execution failed, consult and update Reflexion verbal-reinforcement memory.
        let matched_reflexions = if feedback.status != ExecutionStatus::Succeeded {
            let diag = if feedback.diagnostic_summary.is_empty() {
                format!(
                    "operator `{failed_operator}` failed with status {}",
                    feedback.status
                )
            } else {
                feedback.diagnostic_summary.clone()
            };

            let prior_matches = reasoner.reflexion_memory.retrieve_relevant(
                &diag,
                Some(&failed_operator),
                feedback.timestamp_ms,
                3,
            );

            let directive = prior_matches
                .first()
                .map(|m| m.lesson.corrective_directive.clone())
                .unwrap_or_else(|| {
                    format!(
                        "Avoid repeating `{failed_operator}` under identical preconditions; establish missing guards first"
                    )
                });

            reasoner.reflexion_memory.record_failure_reflection(
                &diag,
                &failed_operator,
                &planner.goal.title,
                format!("runtime failure in `{failed_operator}`: {diag}"),
                directive,
                if feedback.status == ExecutionStatus::HardFailure {
                    avoided_tag
                } else {
                    None
                },
                None,
                feedback.timestamp_ms,
            );
            prior_matches
        } else {
            Vec::new()
        };

        // 2. Run standard HTN observation + minimal-perturbation replanning first.
        let decision = planner.observe_and_replan(feedback)?;

        // If HTN succeeded or repaired cleanly below our MCTS escalation epoch threshold, return immediately.
        let htn_blocked = matches!(decision.strategy, RepairStrategy::EscalateBlocked { .. });
        let epoch_exceeded =
            decision.replan_epoch >= self.config.trigger_mcts_after_replan_epoch
                && feedback.status != ExecutionStatus::Succeeded;

        if !htn_blocked && !epoch_exceeded {
            return Ok(PlanIntervention::HandledByHtn {
                decision,
                matched_reflexions,
            });
        }

        // 3. Before launching open-ended MCTS search, check if competing scientific hypotheses exist
        // and haven't converged yet: if so, schedule the highest-info-gain diagnostic experiment!
        let conv = reasoner.hypothesis_ledger.convergence_report();
        if self.config.auto_schedule_discriminative_experiment
            && conv.active_count >= 2
            && !conv.converged
            && let Some(top_exp) = reasoner.recommend_next_experiment(candidate_experiments)
            && top_exp.expected_info_gain_bits > 0.05
        {
            let exp_spec = candidate_experiments
                .iter()
                .find(|c| c.experiment_id == top_exp.experiment_id);
            let inserted_dag_node_id = if let Some(spec) = exp_spec
                && let Some(ref probe_sig) = spec.probe_task
            {
                self.inject_probe_into_planner(planner, &spec.experiment_id, probe_sig, feedback.timestamp_ms)?
            } else {
                None
            };

            return Ok(PlanIntervention::ScheduledDiagnosticExperiment {
                experiment_id: top_exp.experiment_id,
                observable_id: top_exp.observable_id,
                expected_info_gain_bits: top_exp.expected_info_gain_bits,
                inserted_dag_node_id,
            });
        }

        // 4. Escalate to MCTS / Tree-of-Thoughts deliberative search from live `planner.world_state`!
        if (!self.config.trigger_mcts_on_blocked_escalation && htn_blocked)
            || self.splices_performed >= self.config.max_bridge_splices
        {
            let guidance = format_reflexion_guidance(&matched_reflexions);
            return Ok(PlanIntervention::UnrecoverableEscalation {
                reason: format!(
                    "deliberative bridge budget reached ({}/{}) or MCTS fallback disabled",
                    self.splices_performed, self.config.max_bridge_splices
                ),
                verbal_guidance: guidance,
                hypothesis_status: conv,
            });
        }

        let (_thought_tree, outcome) = reasoner.deliberate(
            self.config.preferred_backend,
            &planner.engine.domain,
            &planner.acceptance_suite,
            simulator,
            planner.world_state.fork_lightweight(),
            &planner.goal.title,
            feedback.timestamp_ms,
        )?;

        if outcome.goal_reached && !outcome.recommended_plan.is_empty() {
            let (retired, spliced) = self.splice_proposals_into_planner(
                planner,
                &outcome,
                feedback.timestamp_ms,
            )?;
            self.splices_performed += 1;
            return Ok(PlanIntervention::SplicedDeliberativePlan {
                backend: outcome.backend_used,
                spliced_node_ids: spliced,
                retired_node_ids: retired,
                matched_reflexions,
            });
        }

        Ok(PlanIntervention::UnrecoverableEscalation {
            reason: format!(
                "deliberative {:?} search explored {} nodes without finding a goal-satisfying trajectory",
                self.config.preferred_backend, outcome.diagnostics.total_nodes
            ),
            verbal_guidance: format_reflexion_guidance(&matched_reflexions),
            hypothesis_status: conv,
        })
    }

    /// Converts a sequence of `ReasoningActionProposal`s from MCTS / ToT into a linear `DynamicTaskDag`
    /// and splices it in place of all unfinished nodes in `planner.dag`, updating `planner.todo_ledger`.
    pub fn splice_proposals_into_planner(
        &mut self,
        planner: &mut HtnGoalPlanner,
        outcome: &DeliberationOutcome,
        now_ms: u64,
    ) -> AutonomyResult<(Vec<String>, Vec<String>)> {
        let replacement_dag = self.proposals_to_dag(planner, &outcome.recommended_plan)?;
        let retired_unfinished: BTreeSet<String> = planner
            .dag
            .nodes()
            .values()
            .filter(|n| n.status != DagNodeStatus::Succeeded)
            .map(|n| n.node_id.clone())
            .collect();

        let spliced_ids: Vec<String> = replacement_dag.nodes().keys().cloned().collect();
        planner
            .dag
            .splice_subgraph(&retired_unfinished, &replacement_dag)?;
        planner.todo_ledger.sync_from_dag(&planner.dag, now_ms)?;

        Ok((retired_unfinished.into_iter().collect(), spliced_ids))
    }

    fn proposals_to_dag(
        &mut self,
        planner: &HtnGoalPlanner,
        proposals: &[ReasoningActionProposal],
    ) -> AutonomyResult<DynamicTaskDag> {
        let mut sub_dag = DynamicTaskDag::new();
        let mut prev_id: Option<String> = None;
        let empty = crate::autonomy_loop::htn::VariableBindings::new();

        for prop in proposals {
            let sig = prop.proposed_task.as_ref().ok_or_else(|| {
                AutonomyError::InvalidDomain(format!(
                    "deliberative proposal `{}` has no bound primitive TaskSignature",
                    prop.label
                ))
            })?;
            let prim = planner
                .engine
                .domain
                .get_primitive(&sig.name)
                .ok_or_else(|| {
                    AutonomyError::InvalidDomain(format!(
                        "deliberative proposal references unknown primitive `{}`",
                        sig.name
                    ))
                })?;
            let bindings = sig
                .bind_formal_params(&prim.params, &empty)?
                .ok_or_else(|| {
                    AutonomyError::InvalidDomain(format!(
                        "arity mismatch binding proposal `{sig}`"
                    ))
                })?;

            self.splice_id_counter += 1;
            let nid = format!("mcts_{:04}", self.splice_id_counter);
            let node = DagNode::from_primitive(
                nid.clone(),
                None,
                sig.clone(),
                bindings,
                prim,
                false,
            );
            sub_dag.add_node(node)?;
            if let Some(prev) = &prev_id {
                sub_dag.add_dependency(prev, &nid)?;
            }
            prev_id = Some(nid);
        }
        sub_dag.refresh_ready_frontier()?;
        Ok(sub_dag)
    }

    fn inject_probe_into_planner(
        &mut self,
        planner: &mut HtnGoalPlanner,
        experiment_id: &str,
        probe_sig: &crate::autonomy_loop::htn::TaskSignature,
        now_ms: u64,
    ) -> AutonomyResult<Option<String>> {
        let Some(prim) = planner.engine.domain.get_primitive(&probe_sig.name) else {
            return Ok(None);
        };
        let empty = crate::autonomy_loop::htn::VariableBindings::new();
        let Some(bindings) = probe_sig.bind_formal_params(&prim.params, &empty)? else {
            return Ok(None);
        };

        self.splice_id_counter += 1;
        let probe_node_id = format!("exp_{experiment_id}_{}", self.splice_id_counter);
        let mut dag_node = DagNode::from_primitive(
            probe_node_id.clone(),
            None,
            probe_sig.clone(),
            bindings,
            prim,
            false,
        );
        dag_node.status = DagNodeStatus::Ready;
        planner.dag.add_node(dag_node)?;
        planner.dag.refresh_ready_frontier()?;

        let todo_item = TodoItem::new(
            format!("todo_{probe_node_id}"),
            format!("Diagnostic experiment `{experiment_id}`: {probe_sig}"),
            TodoPriority::High,
            now_ms,
        )
        .with_dag_node(&probe_node_id);
        let _ = planner.todo_ledger.add_item(todo_item);

        Ok(Some(probe_node_id))
    }
}

fn format_reflexion_guidance(matches: &[ReflexionMatch]) -> String {
    crate::autonomy_loop::reasoning::reflexion::ReflexionMemory::format_verbal_guidance(matches)
}
