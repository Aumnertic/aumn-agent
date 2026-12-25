use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::{AcceptanceSuite, ContractEvalReport};
use crate::autonomy_loop::htn::dag::DynamicTaskDag;
use crate::autonomy_loop::htn::decomposer::{DecomposerConfig, DecompositionTree};
use crate::autonomy_loop::htn::domain::HtnDomain;
use crate::autonomy_loop::htn::plan_inspector::{HtnPlanInspector, PlanInspectionReport};
use crate::autonomy_loop::htn::replanner::{DynamicReplanner, ReplanConfig, ReplanDecision};
use crate::autonomy_loop::htn::scheduler::{CriticalPathReport, DispatchBatch, ResourceQuota};
use crate::autonomy_loop::htn::todo_ledger::{TodoLedger, TodoRollupStats};
use crate::autonomy_loop::htn::world_state::{VariableBindings, WorldState};
use crate::autonomy_loop::htn::HtnPlannerEngine;
use crate::autonomy_loop::{AutonomyResult, EnvironmentFeedback, GoalSpec};

/// Serializable point-in-time snapshot of an active `HtnGoalPlanner` session.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlannerSnapshot {
    pub goal: GoalSpec,
    pub world_state: WorldState,
    pub tree: DecompositionTree,
    pub dag: DynamicTaskDag,
    pub todo_ledger: TodoLedger,
    pub acceptance_suite: AcceptanceSuite,
    pub replan_epoch: usize,
}

/// Unified Devin-style Autonomous Goal Planner orchestrating HTN decomposition, CPM scheduling,
/// dynamic minimal-perturbation replanning, and structured Todo-Ledger synchronization.
#[derive(Debug, Clone)]
pub struct HtnGoalPlanner {
    pub engine: HtnPlannerEngine,
    pub replanner: DynamicReplanner,
    pub goal: GoalSpec,
    pub world_state: WorldState,
    pub tree: DecompositionTree,
    pub dag: DynamicTaskDag,
    pub todo_ledger: TodoLedger,
    pub acceptance_suite: AcceptanceSuite,
}

impl HtnGoalPlanner {
    /// Initializes a live goal-planning session by decomposing `goal`, building its execution DAG,
    /// and populating the synchronized `TodoLedger`.
    #[allow(clippy::too_many_arguments)]
    pub fn initialize(
        domain: HtnDomain,
        decomposer_cfg: DecomposerConfig,
        resource_quota: ResourceQuota,
        replan_cfg: ReplanConfig,
        goal: GoalSpec,
        initial_state: WorldState,
        acceptance_suite: AcceptanceSuite,
        now_ms: u64,
    ) -> AutonomyResult<Self> {
        let engine = HtnPlannerEngine::new(domain, decomposer_cfg, resource_quota);
        let (tree, dag, _cpm) = engine.compile_goal_plan(&goal, &initial_state)?;
        let mut todo_ledger = TodoLedger::new(&goal.goal_id, &goal.title);
        todo_ledger.sync_from_dag(&dag, now_ms)?;

        Ok(Self {
            engine,
            replanner: DynamicReplanner::new(replan_cfg),
            goal,
            world_state: initial_state,
            tree,
            dag,
            todo_ledger,
            acceptance_suite,
        })
    }

    /// Computes critical-path metrics and selects the next resource-feasible concurrent dispatch batch.
    pub fn next_dispatch(&self) -> AutonomyResult<(CriticalPathReport, DispatchBatch)> {
        self.engine
            .next_dispatch_batch(&self.dag, self.goal.deadline_ms)
    }

    /// Marks the given task IDs as running in both the execution DAG and the Todo-ledger.
    pub fn start_tasks(&mut self, node_ids: &[String], now_ms: u64) -> AutonomyResult<()> {
        for id in node_ids {
            self.dag.mark_running(id, &self.world_state)?;
        }
        self.todo_ledger.sync_from_dag(&self.dag, now_ms)?;
        Ok(())
    }

    /// Ingests real environment feedback, executes dynamic minimal-perturbation replanning if needed,
    /// and synchronizes the `TodoLedger` with any newly spliced or retired DAG nodes.
    pub fn observe_and_replan(
        &mut self,
        feedback: &EnvironmentFeedback,
    ) -> AutonomyResult<ReplanDecision> {
        let decision = self.replanner.process_feedback_and_repair(
            &self.engine.domain,
            &self.engine.decomposer,
            &self.goal.root_task,
            &mut self.tree,
            &mut self.dag,
            &mut self.world_state,
            feedback,
        )?;
        self.todo_ledger
            .sync_from_dag(&self.dag, feedback.timestamp_ms)?;
        Ok(decision)
    }

    /// Evaluates whether all DAG tasks, critical Todo items, and goal acceptance criteria are satisfied.
    pub fn verify_goal_completion(
        &self,
    ) -> AutonomyResult<(bool, ContractEvalReport, TodoRollupStats)> {
        let (ac_report, _score) = self
            .acceptance_suite
            .evaluate(&self.world_state, &VariableBindings::new())?;
        let todo_stats = self.todo_ledger.rollup_stats();
        let all_done =
            self.dag.is_all_completed() && ac_report.passed && todo_stats.all_critical_resolved;
        Ok((all_done, ac_report, todo_stats))
    }

    /// Produces a structural plan inspection report combining tree depth, DAG bottlenecks, and completion.
    pub fn inspect(&self) -> AutonomyResult<PlanInspectionReport> {
        let cpm = self
            .engine
            .scheduler
            .analyze(&self.dag, self.goal.deadline_ms)?;
        Ok(HtnPlanInspector::inspect(&self.tree, &self.dag, &cpm))
    }

    /// Exports a serializable durable checkpoint snapshot of all planner state.
    pub fn snapshot(&self) -> PlannerSnapshot {
        PlannerSnapshot {
            goal: self.goal.clone(),
            world_state: self.world_state.clone(),
            tree: self.tree.clone(),
            dag: self.dag.clone(),
            todo_ledger: self.todo_ledger.clone(),
            acceptance_suite: self.acceptance_suite.clone(),
            replan_epoch: self.replanner.replan_epoch(),
        }
    }
}
