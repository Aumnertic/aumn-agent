use std::collections::BTreeSet;
use std::fmt;

use regex::Regex;
use serde::{Deserialize, Serialize};

use crate::autonomy_loop::htn::world_state::{FluentKey, StateValue, VariableBindings, WorldState};
use crate::autonomy_loop::{AutonomyError, AutonomyResult};

/// Relational comparison operators supported over numeric and textual fluents.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ComparisonOp {
    Eq,
    Ne,
    Lt,
    Le,
    Gt,
    Ge,
}

impl fmt::Display for ComparisonOp {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let sym = match self {
            Self::Eq => "==",
            Self::Ne => "!=",
            Self::Lt => "<",
            Self::Le => "<=",
            Self::Gt => ">",
            Self::Ge => ">=",
        };
        f.write_str(sym)
    }
}

/// Composable predicate logic expression evaluated against a `WorldState` and `VariableBindings`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "cond_kind", rename_all = "snake_case")]
pub enum ConditionExpr {
    AlwaysTrue,
    AlwaysFalse,
    FluentExists {
        key_template: String,
    },
    FluentMissing {
        key_template: String,
    },
    BoolIs {
        key_template: String,
        expected: bool,
    },
    NumericCompare {
        key_template: String,
        op: ComparisonOp,
        threshold: f64,
    },
    TextEquals {
        key_template: String,
        expected_template: String,
    },
    TextContains {
        key_template: String,
        needle_template: String,
    },
    TextMatchesRegex {
        key_template: String,
        pattern: String,
    },
    SetContains {
        key_template: String,
        member_template: String,
    },
    SetMinCardinality {
        key_template: String,
        min_count: usize,
    },
    BindingEquals {
        variable: String,
        expected: String,
    },
    All {
        children: Vec<ConditionExpr>,
    },
    Any {
        children: Vec<ConditionExpr>,
    },
    Not {
        child: Box<ConditionExpr>,
    },
}

impl ConditionExpr {
    pub fn bool_true(key_template: impl Into<String>) -> Self {
        Self::BoolIs {
            key_template: key_template.into(),
            expected: true,
        }
    }

    pub fn bool_false(key_template: impl Into<String>) -> Self {
        Self::BoolIs {
            key_template: key_template.into(),
            expected: false,
        }
    }

    pub fn numeric_ge(key_template: impl Into<String>, threshold: f64) -> Self {
        Self::NumericCompare {
            key_template: key_template.into(),
            op: ComparisonOp::Ge,
            threshold,
        }
    }

    pub fn numeric_le(key_template: impl Into<String>, threshold: f64) -> Self {
        Self::NumericCompare {
            key_template: key_template.into(),
            op: ComparisonOp::Le,
            threshold,
        }
    }

    pub fn all(children: Vec<ConditionExpr>) -> Self {
        Self::All { children }
    }

    pub fn any(children: Vec<ConditionExpr>) -> Self {
        Self::Any { children }
    }

    pub fn negate(child: ConditionExpr) -> Self {
        Self::Not {
            child: Box::new(child),
        }
    }

    /// Collects ground fluent keys referenced by this condition under `bindings`.
    pub fn referenced_fluents(&self, bindings: &VariableBindings) -> AutonomyResult<BTreeSet<FluentKey>> {
        let mut out = BTreeSet::new();
        self.collect_fluents(bindings, &mut out)?;
        Ok(out)
    }

    fn collect_fluents(
        &self,
        bindings: &VariableBindings,
        acc: &mut BTreeSet<FluentKey>,
    ) -> AutonomyResult<()> {
        match self {
            Self::AlwaysTrue | Self::AlwaysFalse | Self::BindingEquals { .. } => {}
            Self::FluentExists { key_template }
            | Self::FluentMissing { key_template }
            | Self::BoolIs { key_template, .. }
            | Self::NumericCompare { key_template, .. }
            | Self::TextEquals { key_template, .. }
            | Self::TextContains { key_template, .. }
            | Self::TextMatchesRegex { key_template, .. }
            | Self::SetContains { key_template, .. }
            | Self::SetMinCardinality { key_template, .. } => {
                let resolved = bindings.substitute_template(key_template)?;
                acc.insert(FluentKey::new(resolved));
            }
            Self::All { children } | Self::Any { children } => {
                for child in children {
                    child.collect_fluents(bindings, acc)?;
                }
            }
            Self::Not { child } => child.collect_fluents(bindings, acc)?,
        }
        Ok(())
    }

    /// Evaluates the expression against `state`, returning `Ok(None)` when satisfied or
    /// `Ok(Some(diagnostic))` explaining why the predicate failed.
    pub fn evaluate_diagnostic(
        &self,
        state: &WorldState,
        bindings: &VariableBindings,
    ) -> AutonomyResult<Option<String>> {
        match self {
            Self::AlwaysTrue => Ok(None),
            Self::AlwaysFalse => Ok(Some("explicitly false condition".to_string())),
            Self::FluentExists { key_template } => {
                let key = bindings.substitute_template(key_template)?;
                if state.get(&key).is_some() {
                    Ok(None)
                } else {
                    Ok(Some(format!("expected fluent `{key}` to exist")))
                }
            }
            Self::FluentMissing { key_template } => {
                let key = bindings.substitute_template(key_template)?;
                if state.get(&key).is_none() {
                    Ok(None)
                } else {
                    Ok(Some(format!("expected fluent `{key}` to be absent")))
                }
            }
            Self::BoolIs {
                key_template,
                expected,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let actual = state.get_bool(&key);
                if actual == *expected {
                    Ok(None)
                } else {
                    Ok(Some(format!(
                        "fluent `{key}` expected bool `{expected}`, found `{actual}`"
                    )))
                }
            }
            Self::NumericCompare {
                key_template,
                op,
                threshold,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let Some(actual) = state.get_f64(&key) else {
                    return Ok(Some(format!(
                        "numeric fluent `{key}` missing or non-numeric (needed {op} {threshold})"
                    )));
                };
                let ok = match op {
                    ComparisonOp::Eq => (actual - threshold).abs() <= 1e-9,
                    ComparisonOp::Ne => (actual - threshold).abs() > 1e-9,
                    ComparisonOp::Lt => actual < *threshold,
                    ComparisonOp::Le => actual <= *threshold + 1e-9,
                    ComparisonOp::Gt => actual > *threshold,
                    ComparisonOp::Ge => actual >= *threshold - 1e-9,
                };
                if ok {
                    Ok(None)
                } else {
                    Ok(Some(format!(
                        "numeric fluent `{key}` value {actual:.4} failed `{op} {threshold:.4}`"
                    )))
                }
            }
            Self::TextEquals {
                key_template,
                expected_template,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let expected = bindings.substitute_template(expected_template)?;
                match state.get_text(&key) {
                    Some(actual) if actual == expected => Ok(None),
                    Some(actual) => Ok(Some(format!(
                        "text fluent `{key}` expected \"{expected}\", found \"{actual}\""
                    ))),
                    None => Ok(Some(format!("text fluent `{key}` missing"))),
                }
            }
            Self::TextContains {
                key_template,
                needle_template,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let needle = bindings.substitute_template(needle_template)?;
                match state.get_text(&key) {
                    Some(actual) if actual.contains(&needle) => Ok(None),
                    Some(actual) => Ok(Some(format!(
                        "text fluent `{key}` (\"{actual}\") does not contain \"{needle}\""
                    ))),
                    None => Ok(Some(format!("text fluent `{key}` missing"))),
                }
            }
            Self::TextMatchesRegex {
                key_template,
                pattern,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let regex = Regex::new(pattern).map_err(|err| {
                    AutonomyError::InvalidDomain(format!("invalid contract regex `{pattern}`: {err}"))
                })?;
                match state.get_text(&key) {
                    Some(actual) if regex.is_match(actual) => Ok(None),
                    Some(actual) => Ok(Some(format!(
                        "text fluent `{key}` (\"{actual}\") failed regex `{pattern}`"
                    ))),
                    None => Ok(Some(format!("text fluent `{key}` missing"))),
                }
            }
            Self::SetContains {
                key_template,
                member_template,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let member = bindings.substitute_template(member_template)?;
                match state.get(&key).and_then(StateValue::as_set) {
                    Some(set) if set.contains(&member) => Ok(None),
                    Some(_) => Ok(Some(format!(
                        "set fluent `{key}` does not contain member `{member}`"
                    ))),
                    None => Ok(Some(format!("set fluent `{key}` missing or not a set"))),
                }
            }
            Self::SetMinCardinality {
                key_template,
                min_count,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let count = state
                    .get(&key)
                    .and_then(StateValue::as_set)
                    .map_or(0, BTreeSet::len);
                if count >= *min_count {
                    Ok(None)
                } else {
                    Ok(Some(format!(
                        "set fluent `{key}` cardinality {count} < required {min_count}"
                    )))
                }
            }
            Self::BindingEquals { variable, expected } => match bindings.get(variable) {
                Some(actual) if actual == expected => Ok(None),
                Some(actual) => Ok(Some(format!(
                    "binding `?{variable}` expected `{expected}`, got `{actual}`"
                ))),
                None => Ok(Some(format!("binding `?{variable}` is unbound"))),
            },
            Self::All { children } => {
                let mut failures = Vec::new();
                for child in children {
                    if let Some(reason) = child.evaluate_diagnostic(state, bindings)? {
                        failures.push(reason);
                    }
                }
                if failures.is_empty() {
                    Ok(None)
                } else {
                    Ok(Some(format!("all-of failed: [{}]", failures.join("; "))))
                }
            }
            Self::Any { children } => {
                if children.is_empty() {
                    return Ok(Some("empty any-of disjunction".to_string()));
                }
                let mut failures = Vec::new();
                for child in children {
                    match child.evaluate_diagnostic(state, bindings)? {
                        None => return Ok(None),
                        Some(reason) => failures.push(reason),
                    }
                }
                Ok(Some(format!(
                    "none of disjunction branches matched: [{}]",
                    failures.join(" | ")
                )))
            }
            Self::Not { child } => match child.evaluate_diagnostic(state, bindings)? {
                None => Ok(Some("negated sub-condition unexpectedly held".to_string())),
                Some(_) => Ok(None),
            },
        }
    }

    pub fn is_satisfied(
        &self,
        state: &WorldState,
        bindings: &VariableBindings,
    ) -> AutonomyResult<bool> {
        Ok(self.evaluate_diagnostic(state, bindings)?.is_none())
    }
}

/// Deterministic state mutation applied when simulating or committing a primitive operator.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "effect", rename_all = "snake_case")]
pub enum EffectOp {
    SetBool {
        key_template: String,
        value: bool,
    },
    SetInt {
        key_template: String,
        value: i64,
    },
    SetFloat {
        key_template: String,
        value: f64,
    },
    SetText {
        key_template: String,
        value_template: String,
    },
    AddNumeric {
        key_template: String,
        delta: f64,
    },
    InsertSetMember {
        key_template: String,
        member_template: String,
    },
    RemoveSetMember {
        key_template: String,
        member_template: String,
    },
    DeleteFluent {
        key_template: String,
    },
}

impl EffectOp {
    pub fn set_bool(key_template: impl Into<String>, value: bool) -> Self {
        Self::SetBool {
            key_template: key_template.into(),
            value,
        }
    }

    pub fn set_text(key_template: impl Into<String>, value_template: impl Into<String>) -> Self {
        Self::SetText {
            key_template: key_template.into(),
            value_template: value_template.into(),
        }
    }

    pub fn add_numeric(key_template: impl Into<String>, delta: f64) -> Self {
        Self::AddNumeric {
            key_template: key_template.into(),
            delta,
        }
    }

    pub fn delete_fluent(key_template: impl Into<String>) -> Self {
        Self::DeleteFluent {
            key_template: key_template.into(),
        }
    }

    /// Resolves the target `FluentKey` mutated by this effect under `bindings`.
    pub fn target_fluent(&self, bindings: &VariableBindings) -> AutonomyResult<FluentKey> {
        let tpl = match self {
            Self::SetBool { key_template, .. }
            | Self::SetInt { key_template, .. }
            | Self::SetFloat { key_template, .. }
            | Self::SetText { key_template, .. }
            | Self::AddNumeric { key_template, .. }
            | Self::InsertSetMember { key_template, .. }
            | Self::RemoveSetMember { key_template, .. }
            | Self::DeleteFluent { key_template } => key_template,
        };
        Ok(FluentKey::new(bindings.substitute_template(tpl)?))
    }

    /// Applies the effect directly onto `state`.
    pub fn apply(&self, state: &mut WorldState, bindings: &VariableBindings) -> AutonomyResult<()> {
        match self {
            Self::SetBool {
                key_template,
                value,
            } => {
                let key = bindings.substitute_template(key_template)?;
                state.set(FluentKey::new(key), StateValue::Bool(*value));
            }
            Self::SetInt {
                key_template,
                value,
            } => {
                let key = bindings.substitute_template(key_template)?;
                state.set(FluentKey::new(key), StateValue::Int(*value));
            }
            Self::SetFloat {
                key_template,
                value,
            } => {
                let key = bindings.substitute_template(key_template)?;
                state.set(FluentKey::new(key), StateValue::Float(*value));
            }
            Self::SetText {
                key_template,
                value_template,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let val = bindings.substitute_template(value_template)?;
                state.set(FluentKey::new(key), StateValue::Text(val));
            }
            Self::AddNumeric {
                key_template,
                delta,
            } => {
                let key = bindings.substitute_template(key_template)?;
                state.add_numeric(FluentKey::new(key), *delta);
            }
            Self::InsertSetMember {
                key_template,
                member_template,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let member = bindings.substitute_template(member_template)?;
                state.insert_into_set(FluentKey::new(key), member);
            }
            Self::RemoveSetMember {
                key_template,
                member_template,
            } => {
                let key = bindings.substitute_template(key_template)?;
                let member = bindings.substitute_template(member_template)?;
                state.remove_from_set(&key, &member);
            }
            Self::DeleteFluent { key_template } => {
                let key = bindings.substitute_template(key_template)?;
                state.remove(&key);
            }
        }
        Ok(())
    }

    /// Returns true if applying `self` might clobber (falsify) a `protected_condition` that currently holds.
    pub fn threatens_condition(
        &self,
        baseline: &WorldState,
        bindings: &VariableBindings,
        protected_condition: &ConditionExpr,
        protected_bindings: &VariableBindings,
    ) -> AutonomyResult<bool> {
        if !protected_condition.is_satisfied(baseline, protected_bindings)? {
            return Ok(false);
        }
        let mut probe = baseline.fork_lightweight();
        self.apply(&mut probe, bindings)?;
        Ok(!protected_condition.is_satisfied(&probe, protected_bindings)?)
    }
}

/// Specific violation reported when a precondition, invariant, postcondition, or acceptance rule fails.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractViolation {
    pub phase: String,
    pub rule_label: String,
    pub message: String,
    pub blocking: bool,
}

/// Summary report emitted when validating a `TaskContract` or `AcceptanceSuite`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractEvalReport {
    pub target_name: String,
    pub passed: bool,
    pub checked_count: usize,
    pub violations: Vec<ContractViolation>,
}

impl ContractEvalReport {
    pub fn blocking_violations(&self) -> Vec<&ContractViolation> {
        self.violations.iter().filter(|v| v.blocking).collect()
    }
}

/// Design-by-Contract specification attached to an HTN operator or compound method.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct TaskContract {
    pub preconditions: Vec<(String, ConditionExpr)>,
    pub invariants: Vec<(String, ConditionExpr)>,
    pub postconditions: Vec<(String, ConditionExpr)>,
    pub effects: Vec<EffectOp>,
}

impl TaskContract {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn with_precondition(mut self, label: impl Into<String>, expr: ConditionExpr) -> Self {
        self.preconditions.push((label.into(), expr));
        self
    }

    pub fn with_invariant(mut self, label: impl Into<String>, expr: ConditionExpr) -> Self {
        self.invariants.push((label.into(), expr));
        self
    }

    pub fn with_postcondition(mut self, label: impl Into<String>, expr: ConditionExpr) -> Self {
        self.postconditions.push((label.into(), expr));
        self
    }

    pub fn with_effect(mut self, effect: EffectOp) -> Self {
        self.effects.push(effect);
        self
    }

    pub fn check_preconditions(
        &self,
        target_name: &str,
        state: &WorldState,
        bindings: &VariableBindings,
    ) -> AutonomyResult<ContractEvalReport> {
        let mut violations = Vec::new();
        for (label, expr) in &self.preconditions {
            if let Some(msg) = expr.evaluate_diagnostic(state, bindings)? {
                violations.push(ContractViolation {
                    phase: "precondition".to_string(),
                    rule_label: label.clone(),
                    message: msg,
                    blocking: true,
                });
            }
        }
        for (label, expr) in &self.invariants {
            if let Some(msg) = expr.evaluate_diagnostic(state, bindings)? {
                violations.push(ContractViolation {
                    phase: "invariant_entry".to_string(),
                    rule_label: label.clone(),
                    message: msg,
                    blocking: true,
                });
            }
        }
        Ok(ContractEvalReport {
            target_name: target_name.to_string(),
            passed: violations.is_empty(),
            checked_count: self.preconditions.len() + self.invariants.len(),
            violations,
        })
    }

    pub fn check_postconditions(
        &self,
        target_name: &str,
        state: &WorldState,
        bindings: &VariableBindings,
    ) -> AutonomyResult<ContractEvalReport> {
        let mut violations = Vec::new();
        for (label, expr) in &self.invariants {
            if let Some(msg) = expr.evaluate_diagnostic(state, bindings)? {
                violations.push(ContractViolation {
                    phase: "invariant_exit".to_string(),
                    rule_label: label.clone(),
                    message: msg,
                    blocking: true,
                });
            }
        }
        for (label, expr) in &self.postconditions {
            if let Some(msg) = expr.evaluate_diagnostic(state, bindings)? {
                violations.push(ContractViolation {
                    phase: "postcondition".to_string(),
                    rule_label: label.clone(),
                    message: msg,
                    blocking: true,
                });
            }
        }
        Ok(ContractEvalReport {
            target_name: target_name.to_string(),
            passed: violations.is_empty(),
            checked_count: self.invariants.len() + self.postconditions.len(),
            violations,
        })
    }

    /// Simulates forward execution atomically: checks preconditions/invariants, applies effects
    /// on a scratch state, verifies postconditions/invariants, and commits onto `state` only if clean.
    pub fn apply_transactionally(
        &self,
        target_name: &str,
        state: &mut WorldState,
        bindings: &VariableBindings,
    ) -> AutonomyResult<()> {
        let pre = self.check_preconditions(target_name, state, bindings)?;
        if !pre.passed {
            let joined = pre
                .violations
                .iter()
                .map(|v| format!("{}: {}", v.rule_label, v.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(AutonomyError::ContractFailed {
                target: target_name.to_string(),
                details: joined,
            });
        }

        let mut staged = state.fork_lightweight();
        for eff in &self.effects {
            eff.apply(&mut staged, bindings)?;
        }

        let post = self.check_postconditions(target_name, &staged, bindings)?;
        if !post.passed {
            let joined = post
                .violations
                .iter()
                .map(|v| format!("{}: {}", v.rule_label, v.message))
                .collect::<Vec<_>>()
                .join("; ");
            return Err(AutonomyError::ContractFailed {
                target: target_name.to_string(),
                details: format!("postcondition failed after simulated effects: {joined}"),
            });
        }

        for eff in &self.effects {
            eff.apply(state, bindings)?;
        }
        Ok(())
    }
}

/// Goal-level acceptance criterion with mandatory/advisory severity and weight.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AcceptanceCriterion {
    pub id: String,
    pub description: String,
    pub condition: ConditionExpr,
    pub mandatory: bool,
    pub weight: u32,
}

impl AcceptanceCriterion {
    pub fn mandatory(
        id: impl Into<String>,
        description: impl Into<String>,
        condition: ConditionExpr,
    ) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
            condition,
            mandatory: true,
            weight: 10,
        }
    }

    pub fn advisory(
        id: impl Into<String>,
        description: impl Into<String>,
        condition: ConditionExpr,
        weight: u32,
    ) -> Self {
        Self {
            id: id.into(),
            description: description.into(),
            condition,
            mandatory: false,
            weight: weight.max(1),
        }
    }
}

/// Suite of goal-level acceptance criteria verifying end-to-end completion quality.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct AcceptanceSuite {
    pub goal_id: String,
    pub criteria: Vec<AcceptanceCriterion>,
    pub min_weighted_score_ratio: f64,
}

impl AcceptanceSuite {
    pub fn new(goal_id: impl Into<String>) -> Self {
        Self {
            goal_id: goal_id.into(),
            criteria: Vec::new(),
            min_weighted_score_ratio: 1.0,
        }
    }

    pub fn with_min_score_ratio(mut self, ratio: f64) -> Self {
        self.min_weighted_score_ratio = ratio.clamp(0.0, 1.0);
        self
    }

    pub fn add_criterion(&mut self, criterion: AcceptanceCriterion) {
        self.criteria.push(criterion);
    }

    pub fn evaluate(
        &self,
        state: &WorldState,
        bindings: &VariableBindings,
    ) -> AutonomyResult<(ContractEvalReport, f64)> {
        let mut violations = Vec::new();
        let mut earned_weight: u64 = 0;
        let mut total_weight: u64 = 0;

        for crit in &self.criteria {
            total_weight += u64::from(crit.weight);
            match crit.condition.evaluate_diagnostic(state, bindings)? {
                None => {
                    earned_weight += u64::from(crit.weight);
                }
                Some(reason) => {
                    violations.push(ContractViolation {
                        phase: "acceptance_criterion".to_string(),
                        rule_label: crit.id.clone(),
                        message: format!("{} ({})", crit.description, reason),
                        blocking: crit.mandatory,
                    });
                }
            }
        }

        let ratio = if total_weight == 0 {
            1.0
        } else {
            earned_weight as f64 / total_weight as f64
        };
        let has_blocking = violations.iter().any(|v| v.blocking);
        let passed = !has_blocking && (ratio + 1e-9 >= self.min_weighted_score_ratio);

        let report = ContractEvalReport {
            target_name: self.goal_id.clone(),
            passed,
            checked_count: self.criteria.len(),
            violations,
        };
        Ok((report, ratio))
    }
}
