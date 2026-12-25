use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::dag::{CausalLink, DagNode, DynamicTaskDag};
use crate::autonomy_loop::htn::domain::{
    DecompositionMethod, HtnDomain, OrderingConstraint, TaskSignature,
};
use crate::autonomy_loop::htn::world_state::{VariableBindings, WorldState};
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Tunable bounds and pruning options for the SHOP2-inspired HTN decomposition engine.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecomposerConfig {
    pub max_depth: usize,
    pub max_expanded_nodes: usize,
    pub max_backtracks: usize,
    pub enable_failure_memoization: bool,
    pub infer_causal_links: bool,
}

impl Default for DecomposerConfig {
    fn default() -> Self {
        Self {
            max_depth: 24,
            max_expanded_nodes: 4_096,
            max_backtracks: 512,
            enable_failure_memoization: true,
            infer_causal_links: true,
        }
    }
}

/// Discriminates compound intermediate nodes from primitive executable leaves in a `DecompositionTree`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "node_type", rename_all = "snake_case")]
pub enum DecompositionNodeKind {
    Compound {
        chosen_method_id: String,
        local_orderings: Vec<OrderingConstraint>,
    },
    Primitive {
        operator_name: String,
        tool_binding: String,
        optional: bool,
    },
}

/// Node inside the hierarchical goal decomposition tree produced by `HtnDecomposer`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecompositionNode {
    pub tree_node_id: String,
    pub parent_id: Option<String>,
    pub local_slot_id: String,
    pub depth: usize,
    pub signature: TaskSignature,
    pub bindings: VariableBindings,
    pub kind: DecompositionNodeKind,
    pub children_ids: Vec<String>,
    pub entry_leaf_ids: Vec<String>,
    pub exit_leaf_ids: Vec<String>,
}

/// Diagnostic trace event captured during HTN method search and backtracking.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecompositionStepTrace {
    pub sequence: usize,
    pub depth: usize,
    pub task: String,
    pub candidate_method: Option<String>,
    pub outcome: String,
}

/// Complete hierarchical task decomposition tree with leaf projection to a `DynamicTaskDag`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecompositionTree {
    pub root_id: String,
    pub nodes: BTreeMap<String, DecompositionNode>,
    pub primitive_order: Vec<String>,
    pub projected_edges: Vec<(String, String)>,
    pub backtracks_used: usize,
    pub expanded_count: usize,
    pub simulated_final_state: WorldState,
    pub trace: Vec<DecompositionStepTrace>,
}

impl DecompositionTree {
    pub fn root(&self) -> Option<&DecompositionNode> {
        self.nodes.get(&self.root_id)
    }

    pub fn get_node(&self, id: &str) -> Option<&DecompositionNode> {
        self.nodes.get(id)
    }

    pub fn primitive_count(&self) -> usize {
        self.primitive_order.len()
    }

    /// Finds the nearest compound ancestor of `leaf_or_node_id` (used for local method re-decomposition).
    pub fn parent_compound_of(&self, node_id: &str) -> Option<&DecompositionNode> {
        let cur = self.nodes.get(node_id)?;
        let parent_id = cur.parent_id.as_deref()?;
        let parent = self.nodes.get(parent_id)?;
        match parent.kind {
            DecompositionNodeKind::Compound { .. } => Some(parent),
            DecompositionNodeKind::Primitive { .. } => None,
        }
    }

    /// Collects all primitive leaf IDs descended from `subtree_root_id`.
    pub fn collect_subtree_leaves(&self, subtree_root_id: &str) -> BTreeSet<String> {
        let mut leaves = BTreeSet::new();
        let mut stack = vec![subtree_root_id.to_string()];
        while let Some(cur_id) = stack.pop() {
            if let Some(node) = self.nodes.get(&cur_id) {
                match node.kind {
                    DecompositionNodeKind::Primitive { .. } => {
                        leaves.insert(node.tree_node_id.clone());
                    }
                    DecompositionNodeKind::Compound { .. } => {
                        for child in &node.children_ids {
                            stack.push(child.clone());
                        }
                    }
                }
            }
        }
        leaves
    }

    /// Projects the decomposition tree's primitive leaves, partial-order constraints,
    /// and inferred causal links into an executable `DynamicTaskDag`.
    pub fn build_execution_dag(
        &self,
        domain: &HtnDomain,
        infer_causal_links: bool,
    ) -> AutonomyResult<DynamicTaskDag> {
        let mut dag = DynamicTaskDag::new();

        for leaf_id in &self.primitive_order {
            let tnode = self
                .nodes
                .get(leaf_id)
                .ok_or_else(|| AutonomyError::NodeNotFound(leaf_id.clone()))?;
            let DecompositionNodeKind::Primitive {
                operator_name,
                optional,
                ..
            } = &tnode.kind
            else {
                continue;
            };
            let op = domain.get_primitive(operator_name).ok_or_else(|| {
                AutonomyError::InvalidDomain(format!("missing primitive `{operator_name}`"))
            })?;

            let dag_node = DagNode::from_primitive(
                leaf_id.clone(),
                tnode.parent_id.clone(),
                tnode.signature.clone(),
                tnode.bindings.clone(),
                op,
                *optional,
            );
            dag.add_node(dag_node)?;
        }

        for (before, after) in &self.projected_edges {
            dag.add_dependency(before, after)?;
        }

        if infer_causal_links {
            self.populate_causal_links(&mut dag)?;
        }

        dag.refresh_ready_frontier()?;
        Ok(dag)
    }

    fn populate_causal_links(&self, dag: &mut DynamicTaskDag) -> AutonomyResult<()> {
        // Track the most recent producer in primitive_order for each ground fluent key.
        let mut latest_producer: BTreeMap<String, String> = BTreeMap::new();

        for leaf_id in &self.primitive_order {
            let Some(dag_node) = dag.get_node(leaf_id).cloned() else {
                continue;
            };
            for (rule_label, cond_expr) in &dag_node.contract.preconditions {
                let referenced = cond_expr.referenced_fluents(&dag_node.bindings)?;
                for fluent in referenced {
                    if let Some(prod_id) = latest_producer.get(fluent.as_str()).cloned()
                        && prod_id != *leaf_id
                    {
                        dag.add_dependency(&prod_id, leaf_id)?;
                        dag.add_causal_link(CausalLink {
                            producer_id: prod_id,
                            consumer_id: leaf_id.clone(),
                            fluent_key: fluent,
                            condition_label: rule_label.clone(),
                            protected_expr: cond_expr.clone(),
                        });
                    }
                }
            }
            for effect in &dag_node.contract.effects {
                let mutated = effect.target_fluent(&dag_node.bindings)?;
                latest_producer.insert(mutated.as_str().to_string(), leaf_id.clone());
            }
        }

        // Resolve any causal clobber threats introduced by concurrent branches.
        dag.resolve_causal_threats()?;
        Ok(())
    }
}

struct SearchStats {
    next_id: usize,
    expanded: usize,
    backtracks: usize,
    failed_memo: BTreeSet<(String, String)>,
    trace: Vec<DecompositionStepTrace>,
}

impl SearchStats {
    fn new(id_seed: usize) -> Self {
        Self {
            next_id: id_seed,
            expanded: 0,
            backtracks: 0,
            failed_memo: BTreeSet::new(),
            trace: Vec::new(),
        }
    }

    fn allocate_node_id(&mut self, prefix: &str) -> String {
        self.next_id += 1;
        format!("{prefix}_{:04}", self.next_id)
    }

    fn record_trace(
        &mut self,
        depth: usize,
        task: &TaskSignature,
        method: Option<&str>,
        outcome: impl Into<String>,
    ) {
        let seq = self.trace.len() + 1;
        self.trace.push(DecompositionStepTrace {
            sequence: seq,
            depth,
            task: task.to_string(),
            candidate_method: method.map(ToString::to_string),
            outcome: outcome.into(),
        });
    }
}

/// SHOP2-inspired Hierarchical Task Network decomposer with backtracking and partial-order DAG projection.
#[derive(Debug, Clone)]
pub struct HtnDecomposer {
    config: DecomposerConfig,
}

impl Default for HtnDecomposer {
    fn default() -> Self {
        Self::new(DecomposerConfig::default())
    }
}

impl HtnDecomposer {
    pub fn new(config: DecomposerConfig) -> Self {
        Self { config }
    }

    pub fn config(&self) -> &DecomposerConfig {
        &self.config
    }

    /// Decomposes `root_task` from `initial_state` using `domain`.
    pub fn decompose(
        &self,
        domain: &HtnDomain,
        initial_state: &WorldState,
        root_task: &TaskSignature,
        initial_bindings: &VariableBindings,
    ) -> AutonomyResult<DecompositionTree> {
        let empty_exclusions = BTreeSet::new();
        self.decompose_with_exclusions(
            domain,
            initial_state,
            root_task,
            initial_bindings,
            &empty_exclusions,
            "htn",
            0,
        )
    }

    /// Decomposes `root_task` while forbidding specific `excluded_methods` (used by local replanning).
    pub fn decompose_with_exclusions(
        &self,
        domain: &HtnDomain,
        initial_state: &WorldState,
        root_task: &TaskSignature,
        initial_bindings: &VariableBindings,
        excluded_methods: &BTreeSet<String>,
        id_prefix: &str,
        id_seed: usize,
    ) -> AutonomyResult<DecompositionTree> {
        domain.validate_closure()?;
        let grounded_root = root_task.instantiate(initial_bindings)?;
        let mut working_state = initial_state.fork_lightweight();
        let mut nodes = BTreeMap::new();
        let mut primitive_order = Vec::new();
        let mut projected_edges = Vec::new();
        let mut stats = SearchStats::new(id_seed);

        let root_id = self.expand_task(
            domain,
            &grounded_root,
            initial_bindings,
            None,
            "root",
            false,
            0,
            excluded_methods,
            id_prefix,
            &mut working_state,
            &mut nodes,
            &mut primitive_order,
            &mut projected_edges,
            &mut stats,
        )?;

        Ok(DecompositionTree {
            root_id,
            nodes,
            primitive_order,
            projected_edges,
            backtracks_used: stats.backtracks,
            expanded_count: stats.expanded,
            simulated_final_state: working_state,
            trace: stats.trace,
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn expand_task(
        &self,
        domain: &HtnDomain,
        signature: &TaskSignature,
        parent_bindings: &VariableBindings,
        parent_id: Option<String>,
        local_slot_id: &str,
        optional: bool,
        depth: usize,
        excluded_methods: &BTreeSet<String>,
        id_prefix: &str,
        state: &mut WorldState,
        nodes: &mut BTreeMap<String, DecompositionNode>,
        primitive_order: &mut Vec<String>,
        projected_edges: &mut Vec<(String, String)>,
        stats: &mut SearchStats,
    ) -> AutonomyResult<String> {
        if depth > self.config.max_depth {
            return Err(AutonomyError::DecompositionExhausted {
                reason: format!("exceeded max_depth {}", self.config.max_depth),
            });
        }
        stats.expanded += 1;
        if stats.expanded > self.config.max_expanded_nodes {
            return Err(AutonomyError::DecompositionExhausted {
                reason: format!(
                    "exceeded max_expanded_nodes {}",
                    self.config.max_expanded_nodes
                ),
            });
        }

        let grounded_sig = signature.instantiate(parent_bindings)?;

        // Case 1: Primitive operator leaf.
        if let Some(prim) = domain.get_primitive(&grounded_sig.name) {
            let Some(op_bindings) =
                grounded_sig.bind_formal_params(&prim.params, parent_bindings)?
            else {
                return Err(AutonomyError::InvalidDomain(format!(
                    "arity mismatch binding primitive `{}`",
                    prim.name
                )));
            };

            match prim
                .contract
                .apply_transactionally(&prim.name, state, &op_bindings)
            {
                Ok(()) => {
                    let leaf_id = stats.allocate_node_id(id_prefix);
                    stats.record_trace(depth, &grounded_sig, None, "primitive_accepted");
                    let node = DecompositionNode {
                        tree_node_id: leaf_id.clone(),
                        parent_id,
                        local_slot_id: local_slot_id.to_string(),
                        depth,
                        signature: grounded_sig,
                        bindings: op_bindings,
                        kind: DecompositionNodeKind::Primitive {
                            operator_name: prim.name.clone(),
                            tool_binding: prim.tool_binding.clone(),
                            optional,
                        },
                        children_ids: Vec::new(),
                        entry_leaf_ids: vec![leaf_id.clone()],
                        exit_leaf_ids: vec![leaf_id.clone()],
                    };
                    nodes.insert(leaf_id.clone(), node);
                    primitive_order.push(leaf_id.clone());
                    return Ok(leaf_id);
                }
                Err(err) => {
                    stats.record_trace(
                        depth,
                        &grounded_sig,
                        None,
                        format!("primitive_rejected: {err}"),
                    );
                    return Err(err);
                }
            }
        }

        // Case 2: Compound task decomposed via ranked methods with backtracking.
        let compound = domain
            .get_compound(&grounded_sig.name)
            .ok_or_else(|| {
                AutonomyError::InvalidDomain(format!("unknown task `{}`", grounded_sig.name))
            })?;

        let memo_key = (grounded_sig.to_string(), state.fingerprint());
        if self.config.enable_failure_memoization && stats.failed_memo.contains(&memo_key) {
            stats.record_trace(depth, &grounded_sig, None, "memoized_dead_end");
            return Err(AutonomyError::NoApplicableMethod {
                task: grounded_sig.to_string(),
            });
        }

        let compound_node_id = stats.allocate_node_id(id_prefix);

        for method in &compound.methods {
            if excluded_methods.contains(&method.method_id) {
                stats.record_trace(
                    depth,
                    &grounded_sig,
                    Some(&method.method_id),
                    "excluded_by_policy",
                );
                continue;
            }

            if let Some(result_id) = self.try_apply_method(
                domain,
                &compound_node_id,
                &grounded_sig,
                method,
                parent_bindings,
                parent_id.clone(),
                local_slot_id,
                depth,
                excluded_methods,
                id_prefix,
                state,
                nodes,
                primitive_order,
                projected_edges,
                stats,
            )? {
                return Ok(result_id);
            }
        }

        if self.config.enable_failure_memoization {
            stats.failed_memo.insert(memo_key);
        }
        Err(AutonomyError::NoApplicableMethod {
            task: grounded_sig.to_string(),
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn try_apply_method(
        &self,
        domain: &HtnDomain,
        compound_node_id: &str,
        grounded_sig: &TaskSignature,
        method: &DecompositionMethod,
        parent_bindings: &VariableBindings,
        parent_id: Option<String>,
        local_slot_id: &str,
        depth: usize,
        excluded_methods: &BTreeSet<String>,
        id_prefix: &str,
        state: &mut WorldState,
        nodes: &mut BTreeMap<String, DecompositionNode>,
        primitive_order: &mut Vec<String>,
        projected_edges: &mut Vec<(String, String)>,
        stats: &mut SearchStats,
    ) -> AutonomyResult<Option<String>> {
        let mut fresh_bindings = VariableBindings::new();
        let Some(mut method_bindings) =
            grounded_sig.bind_formal_params(&method.params, &fresh_bindings)?
        else {
            return Ok(None);
        };
        for (k, v) in &method.static_bindings {
            let interpolated = parent_bindings
                .substitute_template(v)
                .unwrap_or_else(|_| v.clone());
            method_bindings.overwrite(k, interpolated);
        }
        // Carry over non-conflicting parent bindings for contextual templates.
        for (pk, pv) in parent_bindings.iter() {
            if !method_bindings.contains(pk) {
                method_bindings.bind(pk, pv);
            }
        }
        fresh_bindings = method_bindings;

        let pre_report =
            method
                .contract
                .check_preconditions(&method.method_id, state, &fresh_bindings)?;
        if !pre_report.passed {
            stats.record_trace(
                depth,
                grounded_sig,
                Some(&method.method_id),
                "method_precondition_failed",
            );
            return Ok(None);
        }

        // Snapshot search state before expanding subtasks so we can cleanly backtrack on failure.
        let saved_state = state.fork_lightweight();
        let saved_nodes_keys: BTreeSet<String> = nodes.keys().cloned().collect();
        let saved_prim_len = primitive_order.len();
        let saved_edges_len = projected_edges.len();

        let linearized = method.linearized_subtasks();
        let mut child_by_local_id: BTreeMap<String, String> = BTreeMap::new();
        let mut children_ids = Vec::with_capacity(linearized.len());
        let mut expansion_failed = false;

        for subtask in linearized {
            match self.expand_task(
                domain,
                &subtask.task,
                &fresh_bindings,
                Some(compound_node_id.to_string()),
                &subtask.local_id,
                subtask.optional,
                depth + 1,
                excluded_methods,
                id_prefix,
                state,
                nodes,
                primitive_order,
                projected_edges,
                stats,
            ) {
                Ok(child_id) => {
                    child_by_local_id.insert(subtask.local_id.clone(), child_id.clone());
                    children_ids.push(child_id);
                }
                Err(AutonomyError::DecompositionExhausted { reason }) => {
                    return Err(AutonomyError::DecompositionExhausted { reason });
                }
                Err(err) => {
                    if subtask.optional {
                        stats.record_trace(
                            depth + 1,
                            &subtask.task,
                            Some(&method.method_id),
                            format!("optional_subtask_skipped: {err}"),
                        );
                        continue;
                    }
                    expansion_failed = true;
                    break;
                }
            }
        }

        if !expansion_failed {
            for eff in &method.contract.effects {
                eff.apply(state, &fresh_bindings)?;
            }
            let post_report =
                method
                    .contract
                    .check_postconditions(&method.method_id, state, &fresh_bindings)?;
            if !post_report.passed || children_ids.is_empty() {
                expansion_failed = true;
            }
        }

        if expansion_failed {
            stats.backtracks += 1;
            if stats.backtracks > self.config.max_backtracks {
                return Err(AutonomyError::DecompositionExhausted {
                    reason: format!("exceeded max_backtracks {}", self.config.max_backtracks),
                });
            }
            *state = saved_state;
            nodes.retain(|k, _| saved_nodes_keys.contains(k));
            primitive_order.truncate(saved_prim_len);
            projected_edges.truncate(saved_edges_len);
            stats.record_trace(
                depth,
                grounded_sig,
                Some(&method.method_id),
                "backtracked_from_method",
            );
            return Ok(None);
        }

        // Project partial-order constraints between expanded child subtrees onto primitive leaves!
        let mut has_incoming_local: BTreeSet<&str> = BTreeSet::new();
        let mut has_outgoing_local: BTreeSet<&str> = BTreeSet::new();
        for ord in &method.orderings {
            if let (Some(u_id), Some(v_id)) = (
                child_by_local_id.get(&ord.before_local_id),
                child_by_local_id.get(&ord.after_local_id),
            ) {
                has_outgoing_local.insert(ord.before_local_id.as_str());
                has_incoming_local.insert(ord.after_local_id.as_str());
                let u_exits = nodes
                    .get(u_id)
                    .map(|n| n.exit_leaf_ids.clone())
                    .unwrap_or_default();
                let v_entries = nodes
                    .get(v_id)
                    .map(|n| n.entry_leaf_ids.clone())
                    .unwrap_or_default();
                for exit_leaf in &u_exits {
                    for entry_leaf in &v_entries {
                        projected_edges.push((exit_leaf.clone(), entry_leaf.clone()));
                    }
                }
            }
        }

        let mut entry_leaf_ids = Vec::new();
        let mut exit_leaf_ids = Vec::new();
        for (local_id, child_id) in &child_by_local_id {
            if let Some(child_node) = nodes.get(child_id) {
                if !has_incoming_local.contains(local_id.as_str()) {
                    entry_leaf_ids.extend(child_node.entry_leaf_ids.iter().cloned());
                }
                if !has_outgoing_local.contains(local_id.as_str()) {
                    exit_leaf_ids.extend(child_node.exit_leaf_ids.iter().cloned());
                }
            }
        }

        stats.record_trace(
            depth,
            grounded_sig,
            Some(&method.method_id),
            "method_committed",
        );

        let compound_node = DecompositionNode {
            tree_node_id: compound_node_id.to_string(),
            parent_id,
            local_slot_id: local_slot_id.to_string(),
            depth,
            signature: grounded_sig.clone(),
            bindings: fresh_bindings,
            kind: DecompositionNodeKind::Compound {
                chosen_method_id: method.method_id.clone(),
                local_orderings: method.orderings.clone(),
            },
            children_ids,
            entry_leaf_ids,
            exit_leaf_ids,
        };
        nodes.insert(compound_node_id.to_string(), compound_node);
        Ok(Some(compound_node_id.to_string()))
    }
}
