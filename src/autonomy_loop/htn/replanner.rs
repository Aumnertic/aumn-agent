use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::dag::{DagNodeStatus, DynamicTaskDag};
use crate::autonomy_loop::htn::decomposer::{
    DecompositionNodeKind, DecompositionTree, HtnDecomposer,
};
use crate::autonomy_loop::htn::domain::{HtnDomain, TaskSignature};
use crate::autonomy_loop::htn::world_state::{VariableBindings, WorldState};
use crate::autonomy_loop::{
    AutonomyError, AutonomyResult, EnvironmentFeedback, ExecutionStatus,
};

/// Classification of unexpected divergence between expected plan state and environment feedback.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiscrepancyKind {
    OperatorExecutionFailed,
    OperatorTimedOut,
    PostconditionViolated,
    CausalLinkClobbered,
    PreconditionInvalidatedForReadyTask,
}

/// Specific discrepancy detected after ingesting an `EnvironmentFeedback` observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObservationDiscrepancy {
    pub kind: DiscrepancyKind,
    pub origin_node_id: String,
    pub impacted_node_id: String,
    pub details: String,
}

/// Graduated minimal-perturbation repair strategy selected by `DynamicReplanner`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "strategy", rename_all = "snake_case")]
pub enum RepairStrategy {
    NoActionNeeded,
    OptionalTaskSkipped {
        skipped_node_id: String,
    },
    RetryInPlace {
        node_id: String,
        attempt: u32,
    },
    LocalSubtreeSwap {
        compound_node_id: String,
        abandoned_method_id: String,
        replacement_method_id: String,
        retired_leaf_ids: Vec<String>,
        inserted_leaf_ids: Vec<String>,
    },
    FullGoalReplan {
        retired_leaf_ids: Vec<String>,
        inserted_leaf_ids: Vec<String>,
    },
    EscalateBlocked {
        reason: String,
    },
}

/// Policy bounds controlling replanning escalation, method blacklisting, and thrash protection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplanConfig {
    pub max_total_replans: usize,
    pub max_local_swaps_per_compound: usize,
    pub allow_full_goal_replan: bool,
    pub max_clobbered_links_before_full_replan: usize,
}

impl Default for ReplanConfig {
    fn default() -> Self {
        Self {
            max_total_replans: 12,
            max_local_swaps_per_compound: 3,
            allow_full_goal_replan: true,
            max_clobbered_links_before_full_replan: 3,
        }
    }
}

/// Outcome returned after evaluating environment feedback and optionally mutating the execution DAG.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplanDecision {
    pub discrepancies: Vec<ObservationDiscrepancy>,
    pub strategy: RepairStrategy,
    pub newly_ready_nodes: Vec<String>,
    pub replan_epoch: usize,
}

/// Historical audit record of a dynamic replanning intervention.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplanAuditEntry {
    pub epoch: usize,
    pub trigger_node_id: String,
    pub timestamp_ms: u64,
    pub discrepancy_count: usize,
    pub strategy: RepairStrategy,
}

/// Dynamic Replanning Engine handling unexpected environment observations with minimal DAG perturbation.
#[derive(Debug, Clone)]
pub struct DynamicReplanner {
    config: ReplanConfig,
    replan_epoch: usize,
    id_seed_counter: usize,
    /// Tracks methods that failed at runtime per compound signature string so we don't repeat them.
    blacklisted_methods_by_signature: BTreeMap<String, BTreeSet<String>>,
    swap_counts_by_compound_id: BTreeMap<String, usize>,
    audit_log: Vec<ReplanAuditEntry>,
}

impl Default for DynamicReplanner {
    fn default() -> Self {
        Self::new(ReplanConfig::default())
    }
}

impl DynamicReplanner {
    pub fn new(config: ReplanConfig) -> Self {
        Self {
            config,
            replan_epoch: 0,
            id_seed_counter: 1_000,
            blacklisted_methods_by_signature: BTreeMap::new(),
            swap_counts_by_compound_id: BTreeMap::new(),
            audit_log: Vec::new(),
        }
    }

    pub fn config(&self) -> &ReplanConfig {
        &self.config
    }

    pub fn replan_epoch(&self) -> usize {
        self.replan_epoch
    }

    pub fn audit_log(&self) -> &[ReplanAuditEntry] {
        &self.audit_log
    }

    /// Processes real-world `feedback` for a node, updates `world_state` and `dag`, diagnoses any
    /// discrepancies against contracts and causal links, and executes minimal-perturbation repair.
    #[allow(clippy::too_many_arguments)]
    pub fn process_feedback_and_repair(
        &mut self,
        domain: &HtnDomain,
        decomposer: &HtnDecomposer,
        root_goal_task: &TaskSignature,
        tree: &mut DecompositionTree,
        dag: &mut DynamicTaskDag,
        world_state: &mut WorldState,
        feedback: &EnvironmentFeedback,
    ) -> AutonomyResult<ReplanDecision> {
        if dag.get_node(&feedback.node_id).is_none() {
            return Err(AutonomyError::NodeNotFound(feedback.node_id.clone()));
        }

        // 1. Apply declared effects first if the operator reported Succeeded, then layer actual observations
        // so unexpected reality overrides optimistic model assumptions!
        if feedback.status == ExecutionStatus::Succeeded {
            dag.mark_succeeded(&feedback.node_id, feedback.duration_ms, world_state)?;
        }
        world_state.apply_observations(&feedback.observed_facts, &feedback.cleared_facts);

        // 2. Detect all discrepancies between updated world_state and plan contracts/causal links.
        let discrepancies = self.detect_discrepancies(dag, world_state, feedback)?;

        if discrepancies.is_empty() && feedback.status == ExecutionStatus::Succeeded {
            let ready = dag.refresh_ready_frontier()?;
            return Ok(ReplanDecision {
                discrepancies,
                strategy: RepairStrategy::NoActionNeeded,
                newly_ready_nodes: ready,
                replan_epoch: self.replan_epoch,
            });
        }

        // Mark failed if either execution failed OR postconditions were violated after nominal success.
        let failure_msg = if feedback.diagnostic_summary.is_empty() {
            discrepancies
                .first()
                .map(|d| d.details.clone())
                .unwrap_or_else(|| "unexpected environment discrepancy".to_string())
        } else {
            feedback.diagnostic_summary.clone()
        };

        let marked_status = if feedback.status != ExecutionStatus::Succeeded
            || discrepancies
                .iter()
                .any(|d| d.kind == DiscrepancyKind::PostconditionViolated)
        {
            Some(dag.mark_failed(&feedback.node_id, &failure_msg)?)
        } else {
            None
        };

        // Check if optional task gracefully degraded to Skipped with no other causal link breakage.
        if marked_status == Some(DagNodeStatus::Skipped)
            && !discrepancies
                .iter()
                .any(|d| d.kind == DiscrepancyKind::CausalLinkClobbered)
        {
            let ready = dag.refresh_ready_frontier()?;
            let strategy = RepairStrategy::OptionalTaskSkipped {
                skipped_node_id: feedback.node_id.clone(),
            };
            self.record_audit(&feedback.node_id, feedback.timestamp_ms, &discrepancies, &strategy);
            return Ok(ReplanDecision {
                discrepancies,
                strategy,
                newly_ready_nodes: ready,
                replan_epoch: self.replan_epoch,
            });
        }

        // 3. Strategy Level 1: Retry in-place if transient failure, idempotent, retries remaining,
        // and preconditions still hold in the observed world state.
        if matches!(
            feedback.status,
            ExecutionStatus::SoftFailure | ExecutionStatus::TimedOut
        ) && let Some(node) = dag.get_node(&feedback.node_id)
            && node.idempotent
            && node.retry_count <= node.max_retries
        {
            let pre_ok = node
                .contract
                .check_preconditions(&node.node_id, world_state, &node.bindings)?
                .passed;
            if pre_ok {
                let attempt = node.retry_count;
                if let Some(n_mut) = dag.get_node_mut(&feedback.node_id) {
                    n_mut.status = DagNodeStatus::Ready;
                }
                let ready = dag.refresh_ready_frontier()?;
                let strategy = RepairStrategy::RetryInPlace {
                    node_id: feedback.node_id.clone(),
                    attempt,
                };
                self.record_audit(
                    &feedback.node_id,
                    feedback.timestamp_ms,
                    &discrepancies,
                    &strategy,
                );
                return Ok(ReplanDecision {
                    discrepancies,
                    strategy,
                    newly_ready_nodes: ready,
                    replan_epoch: self.replan_epoch,
                });
            }
        }

        // Enforce global replan budget before structural graph modification.
        if self.replan_epoch >= self.config.max_total_replans {
            return Err(AutonomyError::ReplanBudgetExceeded {
                attempts: self.replan_epoch,
                max_attempts: self.config.max_total_replans,
            });
        }

        let clobbered_count = discrepancies
            .iter()
            .filter(|d| d.kind == DiscrepancyKind::CausalLinkClobbered)
            .count();

        // 4. Strategy Level 2: Local compound method swap (minimal perturbation!)
        let pivot_node_id = discrepancies
            .first()
            .map(|d| d.impacted_node_id.as_str())
            .unwrap_or(&feedback.node_id);

        if clobbered_count < self.config.max_clobbered_links_before_full_replan
            && let Some((strategy, ready)) = self.try_local_subtree_swap(
                domain,
                decomposer,
                tree,
                dag,
                world_state,
                pivot_node_id,
            )?
        {
            self.replan_epoch += 1;
            self.record_audit(
                &feedback.node_id,
                feedback.timestamp_ms,
                &discrepancies,
                &strategy,
            );
            return Ok(ReplanDecision {
                discrepancies,
                strategy,
                newly_ready_nodes: ready,
                replan_epoch: self.replan_epoch,
            });
        }

        // 5. Strategy Level 3: Full Goal Replan from live WorldState, splicing all unfinished nodes.
        if self.config.allow_full_goal_replan
            && let Some((strategy, ready)) = self.try_full_goal_replan(
                domain,
                decomposer,
                root_goal_task,
                tree,
                dag,
                world_state,
            )?
        {
            self.replan_epoch += 1;
            self.record_audit(
                &feedback.node_id,
                feedback.timestamp_ms,
                &discrepancies,
                &strategy,
            );
            return Ok(ReplanDecision {
                discrepancies,
                strategy,
                newly_ready_nodes: ready,
                replan_epoch: self.replan_epoch,
            });
        }

        // 6. Strategy Level 4: Escalate blocked when no valid method or full plan exists.
        let strategy = RepairStrategy::EscalateBlocked {
            reason: format!(
                "no feasible repair plan from current world state after `{}` failed: {failure_msg}",
                feedback.node_id
            ),
        };
        self.record_audit(
            &feedback.node_id,
            feedback.timestamp_ms,
            &discrepancies,
            &strategy,
        );
        Ok(ReplanDecision {
            discrepancies,
            strategy,
            newly_ready_nodes: Vec::new(),
            replan_epoch: self.replan_epoch,
        })
    }

    /// Diagnoses execution failures, violated postconditions, clobbered causal links,
    /// and invalidated ready-task preconditions.
    pub fn detect_discrepancies(
        &self,
        dag: &DynamicTaskDag,
        world_state: &WorldState,
        feedback: &EnvironmentFeedback,
    ) -> AutonomyResult<Vec<ObservationDiscrepancy>> {
        let mut out = Vec::new();

        match feedback.status {
            ExecutionStatus::Succeeded => {
                if let Some(node) = dag.get_node(&feedback.node_id) {
                    let post = node.contract.check_postconditions(
                        &node.node_id,
                        world_state,
                        &node.bindings,
                    )?;
                    if !post.passed {
                        for v in post.violations {
                            out.push(ObservationDiscrepancy {
                                kind: DiscrepancyKind::PostconditionViolated,
                                origin_node_id: feedback.node_id.clone(),
                                impacted_node_id: feedback.node_id.clone(),
                                details: format!("{}: {}", v.rule_label, v.message),
                            });
                        }
                    }
                }
            }
            ExecutionStatus::TimedOut => {
                out.push(ObservationDiscrepancy {
                    kind: DiscrepancyKind::OperatorTimedOut,
                    origin_node_id: feedback.node_id.clone(),
                    impacted_node_id: feedback.node_id.clone(),
                    details: if feedback.diagnostic_summary.is_empty() {
                        format!("operator `{}` timed out", feedback.node_id)
                    } else {
                        feedback.diagnostic_summary.clone()
                    },
                });
            }
            ExecutionStatus::SoftFailure
            | ExecutionStatus::HardFailure
            | ExecutionStatus::Cancelled => {
                out.push(ObservationDiscrepancy {
                    kind: DiscrepancyKind::OperatorExecutionFailed,
                    origin_node_id: feedback.node_id.clone(),
                    impacted_node_id: feedback.node_id.clone(),
                    details: if feedback.diagnostic_summary.is_empty() {
                        format!("operator `{}` reported {}", feedback.node_id, feedback.status)
                    } else {
                        feedback.diagnostic_summary.clone()
                    },
                });
            }
        }

        // Check active causal links where producer has already Succeeded and consumer has NOT yet run:
        // did unexpected observations clobber the protected condition?
        for link in dag.causal_links() {
            let prod_done = dag
                .get_node(&link.producer_id)
                .is_some_and(|n| n.status == DagNodeStatus::Succeeded);
            let cons_pending = dag.get_node(&link.consumer_id).is_some_and(|n| {
                matches!(n.status, DagNodeStatus::Pending | DagNodeStatus::Ready)
            });
            if prod_done
                && cons_pending
                && let Some(consumer) = dag.get_node(&link.consumer_id)
                && let Some(diag) = link
                    .protected_expr
                    .evaluate_diagnostic(world_state, &consumer.bindings)?
            {
                out.push(ObservationDiscrepancy {
                    kind: DiscrepancyKind::CausalLinkClobbered,
                    origin_node_id: feedback.node_id.clone(),
                    impacted_node_id: link.consumer_id.clone(),
                    details: format!(
                        "causal link {} -> {} on `{}` clobbered: {}",
                        link.producer_id, link.consumer_id, link.fluent_key, diag
                    ),
                });
            }
        }

        // Check currently Ready tasks to see if unexpected observations invalidated their preconditions.
        for ready_node in dag.ready_nodes() {
            if ready_node.node_id == feedback.node_id {
                continue;
            }
            let pre = ready_node.contract.check_preconditions(
                &ready_node.node_id,
                world_state,
                &ready_node.bindings,
            )?;
            if !pre.passed {
                let reason = pre
                    .violations
                    .iter()
                    .map(|v| format!("{}: {}", v.rule_label, v.message))
                    .collect::<Vec<_>>()
                    .join("; ");
                out.push(ObservationDiscrepancy {
                    kind: DiscrepancyKind::PreconditionInvalidatedForReadyTask,
                    origin_node_id: feedback.node_id.clone(),
                    impacted_node_id: ready_node.node_id.clone(),
                    details: reason,
                });
            }
        }

        Ok(out)
    }

    fn try_local_subtree_swap(
        &mut self,
        domain: &HtnDomain,
        decomposer: &HtnDecomposer,
        tree: &mut DecompositionTree,
        dag: &mut DynamicTaskDag,
        world_state: &WorldState,
        impacted_leaf_id: &str,
    ) -> AutonomyResult<Option<(RepairStrategy, Vec<String>)>> {
        // Walk up compound ancestors starting from immediate parent of `impacted_leaf_id`.
        let mut cursor_parent_id = tree
            .get_node(impacted_leaf_id)
            .and_then(|n| n.parent_id.clone())
            .or_else(|| {
                dag.get_node(impacted_leaf_id)
                    .and_then(|n| n.parent_compound_id.clone())
            });

        while let Some(comp_id) = cursor_parent_id {
            let Some(comp_node) = tree.get_node(&comp_id).cloned() else {
                break;
            };
            let swaps_used = self
                .swap_counts_by_compound_id
                .get(&comp_id)
                .copied()
                .unwrap_or(0);
            if swaps_used >= self.config.max_local_swaps_per_compound {
                cursor_parent_id = comp_node.parent_id.clone();
                continue;
            }

            let DecompositionNodeKind::Compound {
                chosen_method_id: failed_method_id,
                ..
            } = &comp_node.kind
            else {
                break;
            };

            let sig_key = comp_node.signature.to_string();
            let excluded = self
                .blacklisted_methods_by_signature
                .entry(sig_key.clone())
                .or_default();
            excluded.insert(failed_method_id.clone());
            let excluded_snapshot = excluded.clone();

            self.id_seed_counter += 100;
            let prefix = format!("rep{}", self.replan_epoch + 1);

            if let Ok(sub_tree) = decomposer.decompose_with_exclusions(
                domain,
                world_state,
                &comp_node.signature,
                &comp_node.bindings,
                &excluded_snapshot,
                &prefix,
                self.id_seed_counter,
            ) {
                let replacement_method_id = sub_tree
                    .root()
                    .and_then(|r| match &r.kind {
                        DecompositionNodeKind::Compound {
                            chosen_method_id, ..
                        } => Some(chosen_method_id.clone()),
                        DecompositionNodeKind::Primitive { .. } => None,
                    })
                    .unwrap_or_else(|| "direct".to_string());

                let sub_dag =
                    sub_tree.build_execution_dag(domain, decomposer.config().infer_causal_links)?;
                let mut retired_leaves = tree.collect_subtree_leaves(&comp_id);
                retired_leaves.insert(impacted_leaf_id.to_string());
                // Filter to unfinished leaves so already-succeeded leaves remain intact.
                let retired_unfinished: BTreeSet<String> = retired_leaves
                    .into_iter()
                    .filter(|id| {
                        dag.get_node(id)
                            .is_some_and(|n| n.status != DagNodeStatus::Succeeded)
                    })
                    .collect();

                let inserted_ids: Vec<String> = sub_dag.nodes().keys().cloned().collect();
                let ready = dag.splice_subgraph(&retired_unfinished, &sub_dag)?;

                // Merge sub_tree nodes into tree and update the compound node's metadata.
                if let Some(sub_root) = sub_tree.root().cloned() {
                    for (nid, mut nval) in sub_tree.nodes {
                        if nid == sub_root.tree_node_id {
                            continue;
                        }
                        if nval.parent_id.as_deref() == Some(&sub_root.tree_node_id) {
                            nval.parent_id = Some(comp_id.clone());
                        }
                        tree.nodes.insert(nid, nval);
                    }
                    if let Some(existing_comp) = tree.nodes.get_mut(&comp_id) {
                        existing_comp.kind = sub_root.kind;
                        existing_comp.children_ids = sub_root.children_ids;
                        existing_comp.entry_leaf_ids = sub_root.entry_leaf_ids;
                        existing_comp.exit_leaf_ids = sub_root.exit_leaf_ids;
                    }
                    tree.primitive_order
                        .retain(|id| !retired_unfinished.contains(id));
                    tree.primitive_order.extend(inserted_ids.iter().cloned());
                }

                *self.swap_counts_by_compound_id.entry(comp_id.clone()).or_insert(0) += 1;

                let strategy = RepairStrategy::LocalSubtreeSwap {
                    compound_node_id: comp_id,
                    abandoned_method_id: failed_method_id.clone(),
                    replacement_method_id,
                    retired_leaf_ids: retired_unfinished.into_iter().collect(),
                    inserted_leaf_ids: inserted_ids,
                };
                return Ok(Some((strategy, ready)));
            }

            cursor_parent_id = comp_node.parent_id.clone();
        }
        Ok(None)
    }

    fn try_full_goal_replan(
        &mut self,
        domain: &HtnDomain,
        decomposer: &HtnDecomposer,
        root_goal_task: &TaskSignature,
        tree: &mut DecompositionTree,
        dag: &mut DynamicTaskDag,
        world_state: &WorldState,
    ) -> AutonomyResult<Option<(RepairStrategy, Vec<String>)>> {
        self.id_seed_counter += 500;
        let prefix = format!("fullrep{}", self.replan_epoch + 1);
        let root_exclusions = self
            .blacklisted_methods_by_signature
            .get(&root_goal_task.to_string())
            .cloned()
            .unwrap_or_default();

        let Ok(new_tree) = decomposer.decompose_with_exclusions(
            domain,
            world_state,
            root_goal_task,
            &VariableBindings::new(),
            &root_exclusions,
            &prefix,
            self.id_seed_counter,
        ) else {
            return Ok(None);
        };

        let new_dag =
            new_tree.build_execution_dag(domain, decomposer.config().infer_causal_links)?;
        let retired_unfinished: BTreeSet<String> = dag
            .nodes()
            .values()
            .filter(|n| n.status != DagNodeStatus::Succeeded)
            .map(|n| n.node_id.clone())
            .collect();

        let inserted_ids: Vec<String> = new_dag.nodes().keys().cloned().collect();
        let ready = dag.splice_subgraph(&retired_unfinished, &new_dag)?;
        *tree = new_tree;

        let strategy = RepairStrategy::FullGoalReplan {
            retired_leaf_ids: retired_unfinished.into_iter().collect(),
            inserted_leaf_ids: inserted_ids,
        };
        Ok(Some((strategy, ready)))
    }

    fn record_audit(
        &mut self,
        trigger_node_id: &str,
        timestamp_ms: u64,
        discrepancies: &[ObservationDiscrepancy],
        strategy: &RepairStrategy,
    ) {
        self.audit_log.push(ReplanAuditEntry {
            epoch: self.replan_epoch,
            trigger_node_id: trigger_node_id.to_string(),
            timestamp_ms,
            discrepancy_count: discrepancies.len(),
            strategy: strategy.clone(),
        });
    }
}
