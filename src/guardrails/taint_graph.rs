use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fmt;

use serde::{Deserialize, Serialize};

use super::taint_label::{ProvenanceOrigin, TaintLabel};

/// Strongly-typed identifier for a tracked variable, prompt block, or tool output in the CaMeL dataflow graph.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct ValueId(pub u64);

impl fmt::Display for ValueId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "val#{}", self.0)
    }
}

/// Distinguishes direct data derivation (`y = f(x)`) from control-flow / planning dependence (`if (x) { call_tool() }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DependencyKind {
    ExplicitDataFlow,
    ImplicitControlFlow,
    LLMContextWindowInfluence,
}

/// Edge in the session provenance DAG recording why a value inherited taint.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaintDependencyEdge {
    pub parent: ValueId,
    pub kind: DependencyKind,
}

/// Tracked value node inside `TaintPropagationGraph`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrackedValueNode {
    pub id: ValueId,
    pub name: String,
    pub operation: String,
    pub label: TaintLabel,
    pub dependencies: Vec<TaintDependencyEdge>,
    pub declassified_by: Option<String>,
}

/// Session-scoped CaMeL taint-propagation DAG tracking explicit data dependencies, implicit control-flow scopes,
/// and LLM context-window contamination across multi-turn tool executions.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TaintPropagationGraph {
    next_id: u64,
    nodes: BTreeMap<ValueId, TrackedValueNode>,
    /// Stack of active control-flow / planner condition `ValueId`s contributing implicit taint to newly created values.
    control_flow_stack: Vec<ValueId>,
    /// Set of values currently loaded into the LLM's active prompt context window.
    active_llm_context: BTreeSet<ValueId>,
}

impl TaintPropagationGraph {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn get(&self, id: ValueId) -> Option<&TrackedValueNode> {
        self.nodes.get(&id)
    }

    pub fn label_of(&self, id: ValueId) -> Option<&TaintLabel> {
        self.nodes.get(&id).map(|n| &n.label)
    }

    /// Registers a fresh root input (e.g., user message, fetched webpage, email body, vault secret, or MCP response).
    pub fn register_source(
        &mut self,
        name: impl Into<String>,
        label: TaintLabel,
        add_to_llm_context: bool,
    ) -> ValueId {
        let id = self.alloc_id();
        let mut effective_label = label;
        let mut dependencies = Vec::new();

        for &cf_id in &self.control_flow_stack {
            if let Some(cf_node) = self.nodes.get(&cf_id) {
                effective_label = effective_label.join(&cf_node.label);
                dependencies.push(TaintDependencyEdge {
                    parent: cf_id,
                    kind: DependencyKind::ImplicitControlFlow,
                });
            }
        }

        let node = TrackedValueNode {
            id,
            name: name.into(),
            operation: "source".to_string(),
            label: effective_label,
            dependencies,
            declassified_by: None,
        };
        self.nodes.insert(id, node);
        if add_to_llm_context {
            self.active_llm_context.insert(id);
        }
        id
    }

    /// Derives a new value from explicit `parents` (e.g. string concatenation, JSON extraction, tool transform),
    /// joining all parent labels and active control-flow scope labels.
    pub fn derive_value(
        &mut self,
        name: impl Into<String>,
        operation: impl Into<String>,
        parents: &[ValueId],
    ) -> ValueId {
        let id = self.alloc_id();
        let mut effective_label = TaintLabel::system_clean();
        let mut dependencies = Vec::with_capacity(parents.len() + self.control_flow_stack.len());

        for &pid in parents {
            if let Some(pnode) = self.nodes.get(&pid) {
                effective_label = effective_label.join(&pnode.label);
                dependencies.push(TaintDependencyEdge {
                    parent: pid,
                    kind: DependencyKind::ExplicitDataFlow,
                });
            }
        }
        for &cf_id in &self.control_flow_stack {
            if !parents.contains(&cf_id)
                && let Some(cf_node) = self.nodes.get(&cf_id)
            {
                effective_label = effective_label.join(&cf_node.label);
                dependencies.push(TaintDependencyEdge {
                    parent: cf_id,
                    kind: DependencyKind::ImplicitControlFlow,
                });
            }
        }

        let node = TrackedValueNode {
            id,
            name: name.into(),
            operation: operation.into(),
            label: effective_label,
            dependencies,
            declassified_by: None,
        };
        self.nodes.insert(id, node);
        id
    }

    /// Models an LLM-generated tool-call argument or reply produced while `active_llm_context` was visible in the prompt:
    /// any untrusted document in the LLM context taints the LLM's chosen output via `LLMContextWindowInfluence`.
    pub fn derive_from_llm_context(&mut self, output_name: impl Into<String>) -> ValueId {
        let id = self.alloc_id();
        let mut effective_label = TaintLabel::system_clean();
        let mut dependencies = Vec::with_capacity(self.active_llm_context.len());

        for &ctx_id in &self.active_llm_context {
            if let Some(ctx_node) = self.nodes.get(&ctx_id) {
                effective_label = effective_label.join(&ctx_node.label);
                dependencies.push(TaintDependencyEdge {
                    parent: ctx_id,
                    kind: DependencyKind::LLMContextWindowInfluence,
                });
            }
        }
        for &cf_id in &self.control_flow_stack {
            if !self.active_llm_context.contains(&cf_id)
                && let Some(cf_node) = self.nodes.get(&cf_id)
            {
                effective_label = effective_label.join(&cf_node.label);
                dependencies.push(TaintDependencyEdge {
                    parent: cf_id,
                    kind: DependencyKind::ImplicitControlFlow,
                });
            }
        }

        let node = TrackedValueNode {
            id,
            name: output_name.into(),
            operation: "llm_generation".to_string(),
            label: effective_label,
            dependencies,
            declassified_by: None,
        };
        self.nodes.insert(id, node);
        id
    }

    /// Pushes a control-flow branch/planner condition onto the implicit-flow stack.
    pub fn push_control_dependency(&mut self, condition_value: ValueId) {
        self.control_flow_stack.push(condition_value);
    }

    pub fn pop_control_dependency(&mut self) -> Option<ValueId> {
        self.control_flow_stack.pop()
    }

    pub fn enter_llm_context(&mut self, value_id: ValueId) {
        if self.nodes.contains_key(&value_id) {
            self.active_llm_context.insert(value_id);
        }
    }

    pub fn evict_from_llm_context(&mut self, value_id: ValueId) {
        self.active_llm_context.remove(&value_id);
    }

    /// Computes the combined ambient `TaintLabel` of the entire active LLM context window.
    pub fn ambient_context_label(&self) -> TaintLabel {
        let mut label = TaintLabel::system_clean();
        for &id in &self.active_llm_context {
            if let Some(node) = self.nodes.get(&id) {
                label = label.join(&node.label);
            }
        }
        label
    }

    /// Records an explicit human-approved declassification on `id`, upgrading its label while keeping full lineage history.
    pub fn record_declassification(
        &mut self,
        id: ValueId,
        approver_receipt: impl Into<String>,
        new_label: TaintLabel,
    ) -> Option<ValueId> {
        let old = self.nodes.get(&id)?.clone();
        let upgraded_id = self.alloc_id();
        let receipt = approver_receipt.into();
        let node = TrackedValueNode {
            id: upgraded_id,
            name: format!("{}:declassified", old.name),
            operation: "human_declassification".to_string(),
            label: new_label,
            dependencies: vec![TaintDependencyEdge {
                parent: id,
                kind: DependencyKind::ExplicitDataFlow,
            }],
            declassified_by: Some(receipt),
        };
        self.nodes.insert(upgraded_id, node);
        Some(upgraded_id)
    }

    /// Traces backward through the DAG to return all untrusted root `ProvenanceOrigin`s contaminating `target`.
    pub fn untrusted_lineage_origins(&self, target: ValueId) -> BTreeSet<ProvenanceOrigin> {
        let mut origins = BTreeSet::new();
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(target);
        queue.push_back(target);

        while let Some(curr) = queue.pop_front() {
            let Some(node) = self.nodes.get(&curr) else {
                continue;
            };
            if node.declassified_by.is_some() && !node.label.is_tainted_untrusted() {
                continue;
            }
            if node.dependencies.is_empty() && node.label.is_tainted_untrusted() {
                origins.extend(node.label.origins.iter().cloned());
            }
            for edge in &node.dependencies {
                if visited.insert(edge.parent) {
                    queue.push_back(edge.parent);
                }
            }
        }
        origins
    }

    /// Produces a human-readable backward taint-explanation chain for audit logs and HITL prompts.
    pub fn explain_lineage(&self, target: ValueId) -> Vec<String> {
        let mut lines = Vec::new();
        let mut visited = BTreeSet::new();
        let mut queue = VecDeque::new();
        visited.insert(target);
        queue.push_back(target);

        while let Some(curr) = queue.pop_front() {
            if let Some(node) = self.nodes.get(&curr) {
                lines.push(format!(
                    "{} `{}` [{}] trust={} conf={} origins={}",
                    node.id,
                    node.name,
                    node.operation,
                    node.label.trust,
                    node.label.confidentiality,
                    node.label.origins.len()
                ));
                for edge in &node.dependencies {
                    if visited.insert(edge.parent) {
                        queue.push_back(edge.parent);
                    }
                }
            }
        }
        lines
    }

    fn alloc_id(&mut self) -> ValueId {
        self.next_id += 1;
        ValueId(self.next_id)
    }
}
