use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::contracts::TaskContract;
use crate::autonomy_loop::htn::scheduler::ResourceKind;
use crate::autonomy_loop::htn::world_state::VariableBindings;
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Argument term inside an HTN task signature: either a concrete ground literal or a logical variable.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "term_kind", content = "value", rename_all = "snake_case")]
pub enum Term {
    Ground(String),
    Variable(String),
}

impl Term {
    pub fn ground(val: impl Into<String>) -> Self {
        Self::Ground(val.into())
    }

    pub fn var(name: impl AsRef<str>) -> Self {
        let stripped = VariableBindings::normalize_var_name(name.as_ref());
        Self::Variable(stripped.to_string())
    }

    /// Parses `?var_name` as a variable and anything else as a ground literal.
    pub fn parse(token: impl AsRef<str>) -> Self {
        let raw = token.as_ref().trim();
        if let Some(stripped) = raw.strip_prefix('?') {
            Self::Variable(stripped.to_string())
        } else {
            Self::Ground(raw.to_string())
        }
    }

    pub fn resolve(&self, bindings: &VariableBindings) -> AutonomyResult<String> {
        match self {
            Self::Ground(val) => Ok(val.clone()),
            Self::Variable(name) => {
                bindings
                    .get(name)
                    .map(ToString::to_string)
                    .ok_or_else(|| AutonomyError::UnboundVariable {
                        variable: name.clone(),
                        context: format!("term ?{name}"),
                    })
            }
        }
    }
}

impl fmt::Display for Term {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Ground(v) => f.write_str(v),
            Self::Variable(v) => write!(f, "?{v}"),
        }
    }
}

/// Invocable task call consisting of a task symbol and positional `Term` arguments.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct TaskSignature {
    pub name: String,
    pub args: Vec<Term>,
}

impl TaskSignature {
    pub fn new(name: impl Into<String>, args: Vec<Term>) -> Self {
        Self {
            name: name.into(),
            args,
        }
    }

    pub fn ground(name: impl Into<String>, args: &[&str]) -> Self {
        Self {
            name: name.into(),
            args: args.iter().map(|s| Term::parse(*s)).collect(),
        }
    }

    pub fn arity(&self) -> usize {
        self.args.len()
    }

    /// Ground all arguments against `bindings`, producing a fully bound signature.
    pub fn instantiate(&self, bindings: &VariableBindings) -> AutonomyResult<TaskSignature> {
        let mut grounded = Vec::with_capacity(self.args.len());
        for arg in &self.args {
            grounded.push(Term::Ground(arg.resolve(bindings)?));
        }
        Ok(TaskSignature {
            name: self.name.clone(),
            args: grounded,
        })
    }

    /// Unifies a formal parameter list (e.g. `["repo", "branch"]`) with a concrete `TaskSignature`,
    /// extending `parent_bindings`.
    pub fn bind_formal_params(
        &self,
        formal_params: &[String],
        parent_bindings: &VariableBindings,
    ) -> AutonomyResult<Option<VariableBindings>> {
        if formal_params.len() != self.args.len() {
            return Ok(None);
        }
        let mut next = parent_bindings.clone();
        for (formal, actual_term) in formal_params.iter().zip(&self.args) {
            let resolved_val = actual_term.resolve(parent_bindings)?;
            if !next.bind(formal, resolved_val) {
                return Ok(None);
            }
        }
        Ok(Some(next))
    }
}

impl fmt::Display for TaskSignature {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let rendered: Vec<String> = self.args.iter().map(ToString::to_string).collect();
        write!(f, "{}({})", self.name, rendered.join(", "))
    }
}

/// Directly executable atomic operator (leaf of an HTN decomposition tree).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PrimitiveOperator {
    pub name: String,
    pub params: Vec<String>,
    pub description: String,
    pub tool_binding: String,
    pub estimated_duration_ms: u64,
    pub cost_units: u32,
    pub idempotent: bool,
    pub max_retries: u32,
    pub resource_demands: BTreeMap<ResourceKind, u64>,
    pub contract: TaskContract,
}

impl PrimitiveOperator {
    pub fn new(
        name: impl Into<String>,
        params: Vec<String>,
        tool_binding: impl Into<String>,
    ) -> Self {
        let normalized_params = params
            .into_iter()
            .map(|p| VariableBindings::normalize_var_name(&p).to_string())
            .collect();
        let mut demands = BTreeMap::new();
        demands.insert(ResourceKind::WorkerSlot, 1);
        Self {
            name: name.into(),
            params: normalized_params,
            description: String::new(),
            tool_binding: tool_binding.into(),
            estimated_duration_ms: 1_000,
            cost_units: 10,
            idempotent: false,
            max_retries: 2,
            resource_demands: demands,
            contract: TaskContract::new(),
        }
    }

    pub fn with_description(mut self, description: impl Into<String>) -> Self {
        self.description = description.into();
        self
    }

    pub fn with_duration_ms(mut self, duration_ms: u64) -> Self {
        self.estimated_duration_ms = duration_ms.max(1);
        self
    }

    pub fn with_cost(mut self, cost_units: u32) -> Self {
        self.cost_units = cost_units;
        self
    }

    pub fn with_idempotent(mut self, idempotent: bool) -> Self {
        self.idempotent = idempotent;
        self
    }

    pub fn with_max_retries(mut self, max_retries: u32) -> Self {
        self.max_retries = max_retries;
        self
    }

    pub fn with_resource_demand(mut self, kind: ResourceKind, units: u64) -> Self {
        if units > 0 {
            self.resource_demands.insert(kind, units);
        }
        self
    }

    pub fn with_contract(mut self, contract: TaskContract) -> Self {
        self.contract = contract;
        self
    }
}

/// Named subtask slot inside a `DecompositionMethod`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtaskSpec {
    pub local_id: String,
    pub task: TaskSignature,
    pub optional: bool,
}

impl SubtaskSpec {
    pub fn new(local_id: impl Into<String>, task: TaskSignature) -> Self {
        Self {
            local_id: local_id.into(),
            task,
            optional: false,
        }
    }

    pub fn optional(mut self) -> Self {
        self.optional = true;
        self
    }
}

/// Partial-order precedence edge `before_local_id -> after_local_id` within a method's subtask network.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct OrderingConstraint {
    pub before_local_id: String,
    pub after_local_id: String,
}

impl OrderingConstraint {
    pub fn new(before_local_id: impl Into<String>, after_local_id: impl Into<String>) -> Self {
        Self {
            before_local_id: before_local_id.into(),
            after_local_id: after_local_id.into(),
        }
    }
}

/// Candidate method reducing an abstract `CompoundTask` into a partially or totally ordered subtask network.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DecompositionMethod {
    pub method_id: String,
    pub compound_task: String,
    pub params: Vec<String>,
    pub preference_score: i64,
    pub static_bindings: BTreeMap<String, String>,
    pub contract: TaskContract,
    pub subtasks: Vec<SubtaskSpec>,
    pub orderings: Vec<OrderingConstraint>,
}

impl DecompositionMethod {
    pub fn new(
        method_id: impl Into<String>,
        compound_task: impl Into<String>,
        params: Vec<String>,
    ) -> Self {
        let normalized = params
            .into_iter()
            .map(|p| VariableBindings::normalize_var_name(&p).to_string())
            .collect();
        Self {
            method_id: method_id.into(),
            compound_task: compound_task.into(),
            params: normalized,
            preference_score: 100,
            static_bindings: BTreeMap::new(),
            contract: TaskContract::new(),
            subtasks: Vec::new(),
            orderings: Vec::new(),
        }
    }

    pub fn with_preference(mut self, preference_score: i64) -> Self {
        self.preference_score = preference_score;
        self
    }

    pub fn with_static_binding(mut self, var: impl AsRef<str>, value: impl Into<String>) -> Self {
        let key = VariableBindings::normalize_var_name(var.as_ref()).to_string();
        self.static_bindings.insert(key, value.into());
        self
    }

    pub fn with_contract(mut self, contract: TaskContract) -> Self {
        self.contract = contract;
        self
    }

    /// Appends subtasks in strict sequential total order (`s_0 -> s_1 -> ... -> s_{n-1}`).
    pub fn with_total_order_subtasks(mut self, subtasks: Vec<SubtaskSpec>) -> Self {
        let mut chains = Vec::new();
        for pair in subtasks.windows(2) {
            chains.push(OrderingConstraint::new(
                pair[0].local_id.clone(),
                pair[1].local_id.clone(),
            ));
        }
        self.subtasks = subtasks;
        self.orderings = chains;
        self
    }

    /// Sets subtasks with explicit partial-order precedence constraints (allowing parallel branches).
    pub fn with_partial_order_subtasks(
        mut self,
        subtasks: Vec<SubtaskSpec>,
        orderings: Vec<OrderingConstraint>,
    ) -> Self {
        self.subtasks = subtasks;
        self.orderings = orderings;
        self
    }

    /// Validates internal structural integrity of this decomposition method.
    pub fn validate(&self) -> AutonomyResult<()> {
        if self.subtasks.is_empty() {
            return Err(AutonomyError::InvalidDomain(format!(
                "method `{}` for `{}` has zero subtasks",
                self.method_id, self.compound_task
            )));
        }

        let mut known_ids = BTreeSet::new();
        for st in &self.subtasks {
            if !known_ids.insert(st.local_id.clone()) {
                return Err(AutonomyError::InvalidDomain(format!(
                    "duplicate subtask local_id `{}` in method `{}`",
                    st.local_id, self.method_id
                )));
            }
        }

        let mut adj: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        let mut indegree: BTreeMap<&str, usize> = BTreeMap::new();
        for st in &self.subtasks {
            indegree.insert(st.local_id.as_str(), 0);
        }
        for edge in &self.orderings {
            if !known_ids.contains(&edge.before_local_id)
                || !known_ids.contains(&edge.after_local_id)
            {
                return Err(AutonomyError::InvalidDomain(format!(
                    "method `{}` references unknown subtask in ordering `{} -> {}`",
                    self.method_id, edge.before_local_id, edge.after_local_id
                )));
            }
            if edge.before_local_id == edge.after_local_id {
                return Err(AutonomyError::InvalidDomain(format!(
                    "self-loop ordering on `{}` in method `{}`",
                    edge.before_local_id, self.method_id
                )));
            }
            adj.entry(edge.before_local_id.as_str())
                .or_default()
                .push(edge.after_local_id.as_str());
            *indegree.entry(edge.after_local_id.as_str()).or_insert(0) += 1;
        }

        // Verify ordering edges form a valid DAG via Kahn's algorithm.
        let mut queue: Vec<&str> = indegree
            .iter()
            .filter_map(|(&id, &deg)| (deg == 0).then_some(id))
            .collect();
        let mut visited = 0usize;
        while let Some(cur) = queue.pop() {
            visited += 1;
            if let Some(neighbors) = adj.get(cur) {
                for &nxt in neighbors {
                    if let Some(deg) = indegree.get_mut(nxt) {
                        *deg -= 1;
                        if *deg == 0 {
                            queue.push(nxt);
                        }
                    }
                }
            }
        }
        if visited != self.subtasks.len() {
            return Err(AutonomyError::InvalidDomain(format!(
                "ordering cycle inside method `{}`",
                self.method_id
            )));
        }

        // Verify all variable terms in subtasks are bound by method params or static_bindings.
        let mut available_vars: BTreeSet<&str> = self.params.iter().map(String::as_str).collect();
        for k in self.static_bindings.keys() {
            available_vars.insert(k.as_str());
        }
        for st in &self.subtasks {
            for arg in &st.task.args {
                if let Term::Variable(v) = arg
                    && !available_vars.contains(v.as_str())
                {
                    return Err(AutonomyError::UnboundVariable {
                        variable: v.clone(),
                        context: format!(
                            "method `{}` subtask `{}` ({})",
                            self.method_id, st.local_id, st.task.name
                        ),
                    });
                }
            }
        }

        Ok(())
    }

    /// Returns a topological linearization of `self.subtasks` respecting `self.orderings`
    /// while preserving declaration order as a deterministic tie-breaker.
    pub fn linearized_subtasks(&self) -> Vec<&SubtaskSpec> {
        let index_by_id: BTreeMap<&str, usize> = self
            .subtasks
            .iter()
            .enumerate()
            .map(|(idx, st)| (st.local_id.as_str(), idx))
            .collect();
        let mut indegree = vec![0usize; self.subtasks.len()];
        let mut adj: Vec<Vec<usize>> = vec![Vec::new(); self.subtasks.len()];
        for edge in &self.orderings {
            if let (Some(&u), Some(&v)) = (
                index_by_id.get(edge.before_local_id.as_str()),
                index_by_id.get(edge.after_local_id.as_str()),
            ) {
                adj[u].push(v);
                indegree[v] += 1;
            }
        }

        let mut ready: BTreeSet<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(i, &d)| (d == 0).then_some(i))
            .collect();
        let mut ordered = Vec::with_capacity(self.subtasks.len());
        while let Some(u) = ready.pop_first() {
            ordered.push(&self.subtasks[u]);
            for &v in &adj[u] {
                indegree[v] -= 1;
                if indegree[v] == 0 {
                    ready.insert(v);
                }
            }
        }
        ordered
    }
}

/// Abstract high-level task decomposed by one or more `DecompositionMethod`s.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompoundTask {
    pub name: String,
    pub arity: usize,
    pub description: String,
    pub methods: Vec<DecompositionMethod>,
}

impl CompoundTask {
    pub fn new(name: impl Into<String>, arity: usize, description: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            arity,
            description: description.into(),
            methods: Vec::new(),
        }
    }
}

/// Complete HTN Planning Domain holding primitive operators and compound tasks/methods.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HtnDomain {
    pub domain_name: String,
    primitives: BTreeMap<String, PrimitiveOperator>,
    compounds: BTreeMap<String, CompoundTask>,
}

impl HtnDomain {
    pub fn new(domain_name: impl Into<String>) -> Self {
        Self {
            domain_name: domain_name.into(),
            primitives: BTreeMap::new(),
            compounds: BTreeMap::new(),
        }
    }

    pub fn register_primitive(&mut self, op: PrimitiveOperator) -> AutonomyResult<()> {
        if self.compounds.contains_key(&op.name) {
            return Err(AutonomyError::InvalidDomain(format!(
                "task `{}` cannot be both primitive and compound",
                op.name
            )));
        }
        self.primitives.insert(op.name.clone(), op);
        Ok(())
    }

    pub fn register_compound(&mut self, task: CompoundTask) -> AutonomyResult<()> {
        if self.primitives.contains_key(&task.name) {
            return Err(AutonomyError::InvalidDomain(format!(
                "task `{}` cannot be both compound and primitive",
                task.name
            )));
        }
        self.compounds.insert(task.name.clone(), task);
        Ok(())
    }

    pub fn register_method(&mut self, method: DecompositionMethod) -> AutonomyResult<()> {
        method.validate()?;
        let compound = self
            .compounds
            .get_mut(&method.compound_task)
            .ok_or_else(|| {
                AutonomyError::InvalidDomain(format!(
                    "compound task `{}` not registered before adding method `{}`",
                    method.compound_task, method.method_id
                ))
            })?;
        if compound.arity != method.params.len() {
            return Err(AutonomyError::InvalidDomain(format!(
                "method `{}` arity {} mismatches compound task `{}` arity {}",
                method.method_id,
                method.params.len(),
                compound.name,
                compound.arity
            )));
        }
        if compound
            .methods
            .iter()
            .any(|m| m.method_id == method.method_id)
        {
            return Err(AutonomyError::InvalidDomain(format!(
                "duplicate method_id `{}` on compound task `{}`",
                method.method_id, compound.name
            )));
        }
        compound.methods.push(method);
        // Keep methods sorted descending by preference_score, tie-breaking by method_id.
        compound.methods.sort_by(|a, b| {
            b.preference_score
                .cmp(&a.preference_score)
                .then_with(|| a.method_id.cmp(&b.method_id))
        });
        Ok(())
    }

    pub fn get_primitive(&self, name: &str) -> Option<&PrimitiveOperator> {
        self.primitives.get(name)
    }

    pub fn get_compound(&self, name: &str) -> Option<&CompoundTask> {
        self.compounds.get(name)
    }

    pub fn is_primitive(&self, name: &str) -> bool {
        self.primitives.contains_key(name)
    }

    pub fn is_compound(&self, name: &str) -> bool {
        self.compounds.contains_key(name)
    }

    pub fn primitive_count(&self) -> usize {
        self.primitives.len()
    }

    pub fn compound_count(&self) -> usize {
        self.compounds.len()
    }

    /// Validates that every subtask referenced across all methods points to a registered
    /// primitive or compound task with matching arity, and every compound task has >= 1 method.
    pub fn validate_closure(&self) -> AutonomyResult<()> {
        for (cname, compound) in &self.compounds {
            if compound.methods.is_empty() {
                return Err(AutonomyError::InvalidDomain(format!(
                    "compound task `{cname}` has no registered decomposition methods"
                )));
            }
            for method in &compound.methods {
                method.validate()?;
                for st in &method.subtasks {
                    let expected_arity = if let Some(prim) = self.primitives.get(&st.task.name) {
                        prim.params.len()
                    } else if let Some(comp) = self.compounds.get(&st.task.name) {
                        comp.arity
                    } else {
                        return Err(AutonomyError::InvalidDomain(format!(
                            "method `{}` references unregistered subtask `{}`",
                            method.method_id, st.task.name
                        )));
                    };
                    if st.task.arity() != expected_arity {
                        return Err(AutonomyError::InvalidDomain(format!(
                            "method `{}` subtask `{}` invokes `{}` with {} args, expected {}",
                            method.method_id,
                            st.local_id,
                            st.task.name,
                            st.task.arity(),
                            expected_arity
                        )));
                    }
                }
            }
        }
        Ok(())
    }
}
