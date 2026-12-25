use std::collections::{BTreeMap, BTreeSet};
use std::net::IpAddr;

use serde::{Deserialize, Serialize};
use thiserror::Error;

use super::cedar_ast::{
    ActionConstraint, BinaryOp, ConditionKind, EntityOrSlot, Expr, ExtFunction, LiteralValue,
    PolicyEffect, PolicyId, PolicySet, PolicyStatement, PolicyVar, PrincipalConstraint,
    ResourceConstraint, SlotId, UnaryOp,
};
use super::cedar_parser::CedarParser;
use super::entity::{AttrValue, EntityUid, FixedDecimal};
use super::hierarchy::EntityHierarchyStore;
use super::ssrf_guard::IpCidr;

/// Authorization tuple `(Principal, Action, Resource, Context)` submitted to the Cedar evaluator.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthzRequest {
    pub principal: EntityUid,
    pub action: EntityUid,
    pub resource: EntityUid,
    pub context: BTreeMap<String, AttrValue>,
}

impl AuthzRequest {
    pub fn new(principal: EntityUid, action: EntityUid, resource: EntityUid) -> Self {
        Self {
            principal,
            action,
            resource,
            context: BTreeMap::new(),
        }
    }

    pub fn with_context_attr(mut self, key: impl Into<String>, value: AttrValue) -> Self {
        self.context.insert(key.into(), value);
        self
    }
}

/// Binary outcome of Cedar policy evaluation (default-deny, forbid-overrides-permit).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum DecisionEffect {
    Allow,
    Deny,
}

/// Per-policy runtime evaluation error isolated from crashing other policies.
#[derive(Debug, Error, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[error("policy `{policy_id}` evaluation error: {reason}")]
pub struct PolicyEvalDiagnostic {
    pub policy_id: PolicyId,
    pub effect: PolicyEffect,
    pub reason: String,
}

/// Complete authorization verdict with matched policy IDs, advice strings, and error diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthzResponse {
    pub decision: DecisionEffect,
    pub determining_policies: Vec<PolicyId>,
    pub matched_permits: Vec<PolicyId>,
    pub matched_forbids: Vec<PolicyId>,
    pub advice: Vec<String>,
    pub errors: Vec<PolicyEvalDiagnostic>,
}

impl AuthzResponse {
    pub fn is_allowed(&self) -> bool {
        self.decision == DecisionEffect::Allow
    }
}

/// Cedar-inspired capability policy evaluator with optional fail-closed forbid error handling.
#[derive(Debug, Clone)]
pub struct CedarAuthorizer {
    pub fail_closed_on_forbid_error: bool,
}

impl Default for CedarAuthorizer {
    fn default() -> Self {
        Self {
            fail_closed_on_forbid_error: true,
        }
    }
}

impl CedarAuthorizer {
    pub fn new(fail_closed_on_forbid_error: bool) -> Self {
        Self {
            fail_closed_on_forbid_error,
        }
    }

    /// Evaluates `(Principal, Action, Resource, Context)` against all static and template-linked policies.
    pub fn is_authorized(
        &self,
        request: &AuthzRequest,
        policies: &PolicySet,
        entities: &EntityHierarchyStore,
    ) -> AuthzResponse {
        let mut matched_permits = Vec::new();
        let mut matched_forbids = Vec::new();
        let mut advice = Vec::new();
        let mut errors = Vec::new();
        let empty_bindings = BTreeMap::new();

        for stmt in policies.static_policies() {
            self.eval_single_statement(
                &stmt.id,
                stmt,
                &empty_bindings,
                request,
                entities,
                &mut matched_permits,
                &mut matched_forbids,
                &mut advice,
                &mut errors,
            );
        }

        for link in policies.links() {
            if let Some(tpl) = policies.get_template(&link.template_id) {
                self.eval_single_statement(
                    &link.link_id,
                    tpl,
                    &link.bindings,
                    request,
                    entities,
                    &mut matched_permits,
                    &mut matched_forbids,
                    &mut advice,
                    &mut errors,
                );
            } else {
                errors.push(PolicyEvalDiagnostic {
                    policy_id: link.link_id.clone(),
                    effect: PolicyEffect::Forbid,
                    reason: format!("missing referenced template `{}`", link.template_id),
                });
            }
        }

        let forbid_errored = self.fail_closed_on_forbid_error
            && errors.iter().any(|e| e.effect == PolicyEffect::Forbid);

        let (decision, determining_policies) = if !matched_forbids.is_empty() || forbid_errored {
            (DecisionEffect::Deny, matched_forbids.clone())
        } else if !matched_permits.is_empty() {
            (DecisionEffect::Allow, matched_permits.clone())
        } else {
            (DecisionEffect::Deny, Vec::new())
        };

        AuthzResponse {
            decision,
            determining_policies,
            matched_permits,
            matched_forbids,
            advice,
            errors,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn eval_single_statement(
        &self,
        effective_id: &PolicyId,
        stmt: &PolicyStatement,
        bindings: &BTreeMap<SlotId, EntityUid>,
        request: &AuthzRequest,
        entities: &EntityHierarchyStore,
        matched_permits: &mut Vec<PolicyId>,
        matched_forbids: &mut Vec<PolicyId>,
        advice: &mut Vec<String>,
        errors: &mut Vec<PolicyEvalDiagnostic>,
    ) {
        let outcome = self.matches_statement(stmt, bindings, request, entities);
        match outcome {
            Ok(true) => {
                if let Some(note) = stmt.annotations.advice() {
                    advice.push(format!("[{}] {}", effective_id, note));
                }
                match stmt.effect {
                    PolicyEffect::Permit => matched_permits.push(effective_id.clone()),
                    PolicyEffect::Forbid => matched_forbids.push(effective_id.clone()),
                }
            }
            Ok(false) => {}
            Err(reason) => {
                errors.push(PolicyEvalDiagnostic {
                    policy_id: effective_id.clone(),
                    effect: stmt.effect,
                    reason,
                });
            }
        }
    }

    fn matches_statement(
        &self,
        stmt: &PolicyStatement,
        bindings: &BTreeMap<SlotId, EntityUid>,
        request: &AuthzRequest,
        entities: &EntityHierarchyStore,
    ) -> Result<bool, String> {
        if !matches_principal(&stmt.principal, bindings, &request.principal, entities)? {
            return Ok(false);
        }
        if !matches_action(&stmt.action, &request.action, entities) {
            return Ok(false);
        }
        if !matches_resource(&stmt.resource, bindings, &request.resource, entities)? {
            return Ok(false);
        }

        let ctx = EvalEnv {
            request,
            entities,
            bindings,
        };
        for cond in &stmt.conditions {
            let val = ctx.eval_expr(&cond.expr)?;
            let b = val.as_bool().ok_or_else(|| {
                format!(
                    "condition expression must evaluate to Bool, got {}",
                    val.type_name()
                )
            })?;
            match cond.kind {
                ConditionKind::When if !b => return Ok(false),
                ConditionKind::Unless if b => return Ok(false),
                _ => {}
            }
        }
        Ok(true)
    }
}

fn matches_principal(
    constraint: &PrincipalConstraint,
    bindings: &BTreeMap<SlotId, EntityUid>,
    actual: &EntityUid,
    entities: &EntityHierarchyStore,
) -> Result<bool, String> {
    match constraint {
        PrincipalConstraint::Any => Ok(true),
        PrincipalConstraint::Eq(target) => {
            let uid = resolve_slot(target, bindings)?;
            Ok(actual == uid)
        }
        PrincipalConstraint::In(target) => {
            let uid = resolve_slot(target, bindings)?;
            Ok(entities.is_in_hierarchy(actual, uid))
        }
        PrincipalConstraint::Is(ty) => Ok(actual.has_type(ty)),
        PrincipalConstraint::IsIn(ty, target) => {
            if !actual.has_type(ty) {
                return Ok(false);
            }
            let uid = resolve_slot(target, bindings)?;
            Ok(entities.is_in_hierarchy(actual, uid))
        }
    }
}

fn matches_action(
    constraint: &ActionConstraint,
    actual: &EntityUid,
    entities: &EntityHierarchyStore,
) -> bool {
    match constraint {
        ActionConstraint::Any => true,
        ActionConstraint::Eq(uid) => actual == uid,
        ActionConstraint::In(list) => entities.is_in_any(actual, list.iter()),
    }
}

fn matches_resource(
    constraint: &ResourceConstraint,
    bindings: &BTreeMap<SlotId, EntityUid>,
    actual: &EntityUid,
    entities: &EntityHierarchyStore,
) -> Result<bool, String> {
    match constraint {
        ResourceConstraint::Any => Ok(true),
        ResourceConstraint::Eq(target) => {
            let uid = resolve_slot(target, bindings)?;
            Ok(actual == uid)
        }
        ResourceConstraint::In(target) => {
            let uid = resolve_slot(target, bindings)?;
            Ok(entities.is_in_hierarchy(actual, uid))
        }
        ResourceConstraint::Is(ty) => Ok(actual.has_type(ty)),
        ResourceConstraint::IsIn(ty, target) => {
            if !actual.has_type(ty) {
                return Ok(false);
            }
            let uid = resolve_slot(target, bindings)?;
            Ok(entities.is_in_hierarchy(actual, uid))
        }
    }
}

fn resolve_slot<'a>(
    target: &'a EntityOrSlot,
    bindings: &'a BTreeMap<SlotId, EntityUid>,
) -> Result<&'a EntityUid, String> {
    target
        .resolve(bindings)
        .ok_or_else(|| "unbound template slot during evaluation".to_string())
}

struct EvalEnv<'a> {
    request: &'a AuthzRequest,
    entities: &'a EntityHierarchyStore,
    bindings: &'a BTreeMap<SlotId, EntityUid>,
}

impl<'a> EvalEnv<'a> {
    fn eval_expr(&self, expr: &Expr) -> Result<AttrValue, String> {
        match expr {
            Expr::Literal(lit) => Ok(match lit {
                LiteralValue::Bool(b) => AttrValue::Bool(*b),
                LiteralValue::Long(n) => AttrValue::Long(*n),
                LiteralValue::String(s) => AttrValue::String(s.clone()),
                LiteralValue::EntityUid(uid) => AttrValue::EntityRef(uid.clone()),
            }),
            Expr::Var(var) => Ok(match var {
                PolicyVar::Principal => AttrValue::EntityRef(self.request.principal.clone()),
                PolicyVar::Action => AttrValue::EntityRef(self.request.action.clone()),
                PolicyVar::Resource => AttrValue::EntityRef(self.request.resource.clone()),
                PolicyVar::Context => AttrValue::Record(self.request.context.clone()),
            }),
            Expr::Slot(slot) => {
                let uid = self
                    .bindings
                    .get(slot)
                    .ok_or_else(|| format!("unbound template slot `{slot}`"))?;
                Ok(AttrValue::EntityRef(uid.clone()))
            }
            Expr::Unary { op, expr: inner } => {
                let val = self.eval_expr(inner)?;
                match op {
                    UnaryOp::Not => {
                        let b = val.as_bool().ok_or_else(|| {
                            format!("`!` expects Bool operand, got {}", val.type_name())
                        })?;
                        Ok(AttrValue::Bool(!b))
                    }
                    UnaryOp::Neg => {
                        let n = val.as_long().ok_or_else(|| {
                            format!("unary `-` expects Long operand, got {}", val.type_name())
                        })?;
                        n.checked_neg()
                            .map(AttrValue::Long)
                            .ok_or_else(|| "integer overflow in unary negation".to_string())
                    }
                }
            }
            Expr::Binary { op, left, right } => self.eval_binary(*op, left, right),
            Expr::IfThenElse {
                cond,
                then_branch,
                else_branch,
            } => {
                let c = self.eval_expr(cond)?;
                let b = c.as_bool().ok_or_else(|| {
                    format!("`if` condition must be Bool, got {}", c.type_name())
                })?;
                if b {
                    self.eval_expr(then_branch)
                } else {
                    self.eval_expr(else_branch)
                }
            }
            Expr::GetAttr { target, attr } => {
                let base = self.eval_expr(target)?;
                match base {
                    AttrValue::Record(map) => map
                        .get(attr)
                        .cloned()
                        .ok_or_else(|| format!("missing record attribute `{attr}`")),
                    AttrValue::EntityRef(uid) => {
                        let node = self
                            .entities
                            .get(&uid)
                            .ok_or_else(|| format!("entity `{uid}` not found in store"))?;
                        node.get_attr(attr)
                            .cloned()
                            .ok_or_else(|| format!("entity `{uid}` missing attribute `{attr}`"))
                    }
                    other => Err(format!(
                        "cannot access attribute `.{attr}` on {}",
                        other.type_name()
                    )),
                }
            }
            Expr::HasAttr { target, attr } => {
                let base = self.eval_expr(target)?;
                match base {
                    AttrValue::Record(map) => Ok(AttrValue::Bool(map.contains_key(attr))),
                    AttrValue::EntityRef(uid) => {
                        let present = self
                            .entities
                            .get(&uid)
                            .is_some_and(|node| node.attrs.contains_key(attr));
                        Ok(AttrValue::Bool(present))
                    }
                    other => Err(format!(
                        "`has` expects Record or EntityRef, got {}",
                        other.type_name()
                    )),
                }
            }
            Expr::HasTag { target, tag } => {
                let base = self.eval_expr(target)?;
                let tag_val = self.eval_expr(tag)?;
                let uid = base.as_entity().ok_or_else(|| {
                    format!("`hasTag` expects EntityRef, got {}", base.type_name())
                })?;
                let key = tag_val.as_str().ok_or_else(|| {
                    format!("`hasTag` key must be String, got {}", tag_val.type_name())
                })?;
                let present = self
                    .entities
                    .get(uid)
                    .is_some_and(|node| node.tags.contains_key(key));
                Ok(AttrValue::Bool(present))
            }
            Expr::GetTag { target, tag } => {
                let base = self.eval_expr(target)?;
                let tag_val = self.eval_expr(tag)?;
                let uid = base.as_entity().ok_or_else(|| {
                    format!("`getTag` expects EntityRef, got {}", base.type_name())
                })?;
                let key = tag_val.as_str().ok_or_else(|| {
                    format!("`getTag` key must be String, got {}", tag_val.type_name())
                })?;
                let node = self
                    .entities
                    .get(uid)
                    .ok_or_else(|| format!("entity `{uid}` not found for `getTag`"))?;
                node.get_tag(key)
                    .cloned()
                    .ok_or_else(|| format!("entity `{uid}` missing tag `{key}`"))
            }
            Expr::Like { target, pattern } => {
                let val = self.eval_expr(target)?;
                let s = val.as_str().ok_or_else(|| {
                    format!("`like` expects String left-hand side, got {}", val.type_name())
                })?;
                Ok(AttrValue::Bool(pattern.is_match(s)))
            }
            Expr::IsType {
                target,
                entity_type,
                in_entity,
            } => {
                let val = self.eval_expr(target)?;
                let uid = val.as_entity().ok_or_else(|| {
                    format!("`is` expects EntityRef, got {}", val.type_name())
                })?;
                if !uid.has_type(entity_type) {
                    return Ok(AttrValue::Bool(false));
                }
                if let Some(in_expr) = in_entity {
                    let rhs = self.eval_expr(in_expr)?;
                    return self.eval_in_membership(uid, &rhs).map(AttrValue::Bool);
                }
                Ok(AttrValue::Bool(true))
            }
            Expr::SetLiteral(items) => {
                let mut set = BTreeSet::new();
                for item in items {
                    set.insert(self.eval_expr(item)?);
                }
                Ok(AttrValue::Set(set))
            }
            Expr::RecordLiteral(fields) => {
                let mut map = BTreeMap::new();
                for (k, v) in fields {
                    map.insert(k.clone(), self.eval_expr(v)?);
                }
                Ok(AttrValue::Record(map))
            }
            Expr::ExtCall { func, args } => self.eval_ext_call(func, args),
        }
    }

    fn eval_binary(&self, op: BinaryOp, left: &Expr, right: &Expr) -> Result<AttrValue, String> {
        match op {
            BinaryOp::And => {
                let lv = self.eval_expr(left)?;
                let lb = lv.as_bool().ok_or_else(|| {
                    format!("`&&` left operand must be Bool, got {}", lv.type_name())
                })?;
                if !lb {
                    return Ok(AttrValue::Bool(false));
                }
                let rv = self.eval_expr(right)?;
                let rb = rv.as_bool().ok_or_else(|| {
                    format!("`&&` right operand must be Bool, got {}", rv.type_name())
                })?;
                Ok(AttrValue::Bool(rb))
            }
            BinaryOp::Or => {
                let lv = self.eval_expr(left)?;
                let lb = lv.as_bool().ok_or_else(|| {
                    format!("`||` left operand must be Bool, got {}", lv.type_name())
                })?;
                if lb {
                    return Ok(AttrValue::Bool(true));
                }
                let rv = self.eval_expr(right)?;
                let rb = rv.as_bool().ok_or_else(|| {
                    format!("`||` right operand must be Bool, got {}", rv.type_name())
                })?;
                Ok(AttrValue::Bool(rb))
            }
            BinaryOp::Eq => Ok(AttrValue::Bool(self.eval_expr(left)? == self.eval_expr(right)?)),
            BinaryOp::NotEq => {
                Ok(AttrValue::Bool(self.eval_expr(left)? != self.eval_expr(right)?))
            }
            BinaryOp::In => {
                let lv = self.eval_expr(left)?;
                let rv = self.eval_expr(right)?;
                let uid = lv.as_entity().ok_or_else(|| {
                    format!("`in` left operand must be EntityRef, got {}", lv.type_name())
                })?;
                self.eval_in_membership(uid, &rv).map(AttrValue::Bool)
            }
            BinaryOp::Less | BinaryOp::LessEq | BinaryOp::Greater | BinaryOp::GreaterEq => {
                let lv = self.eval_expr(left)?;
                let rv = self.eval_expr(right)?;
                let cmp = match (&lv, &rv) {
                    (AttrValue::Long(a), AttrValue::Long(b)) => a.cmp(b),
                    (AttrValue::Decimal(a), AttrValue::Decimal(b)) => a.cmp(b),
                    _ => {
                        return Err(format!(
                            "relational comparison requires matching Long or Decimal operands, got {} and {}",
                            lv.type_name(),
                            rv.type_name()
                        ));
                    }
                };
                let ok = match op {
                    BinaryOp::Less => cmp.is_lt(),
                    BinaryOp::LessEq => cmp.is_le(),
                    BinaryOp::Greater => cmp.is_gt(),
                    BinaryOp::GreaterEq => cmp.is_ge(),
                    _ => unreachable!(),
                };
                Ok(AttrValue::Bool(ok))
            }
            BinaryOp::Add | BinaryOp::Sub | BinaryOp::Mul => {
                let a = self
                    .eval_expr(left)?
                    .as_long()
                    .ok_or_else(|| "arithmetic left operand must be Long".to_string())?;
                let b = self
                    .eval_expr(right)?
                    .as_long()
                    .ok_or_else(|| "arithmetic right operand must be Long".to_string())?;
                let res = match op {
                    BinaryOp::Add => a.checked_add(b),
                    BinaryOp::Sub => a.checked_sub(b),
                    BinaryOp::Mul => a.checked_mul(b),
                    _ => unreachable!(),
                }
                .ok_or_else(|| "integer arithmetic overflow in policy expression".to_string())?;
                Ok(AttrValue::Long(res))
            }
        }
    }

    fn eval_in_membership(&self, child: &EntityUid, rhs: &AttrValue) -> Result<bool, String> {
        match rhs {
            AttrValue::EntityRef(anc) => Ok(self.entities.is_in_hierarchy(child, anc)),
            AttrValue::Set(items) => {
                let mut ancestors = Vec::with_capacity(items.len());
                for item in items {
                    let uid = item.as_entity().ok_or_else(|| {
                        format!(
                            "`in` set elements must all be EntityRef, found {}",
                            item.type_name()
                        )
                    })?;
                    ancestors.push(uid);
                }
                Ok(self.entities.is_in_any(child, ancestors))
            }
            other => Err(format!(
                "`in` right operand must be EntityRef or Set<EntityRef>, got {}",
                other.type_name()
            )),
        }
    }

    fn eval_ext_call(&self, func: &ExtFunction, args: &[Expr]) -> Result<AttrValue, String> {
        let mut evaluated = Vec::with_capacity(args.len());
        for arg in args {
            evaluated.push(self.eval_expr(arg)?);
        }
        match func {
            ExtFunction::Ip => {
                let raw = expect_arg_str(&evaluated, 0, "ip")?;
                if let Ok(cidr) = IpCidr::parse(raw)
                    && cidr.is_host_address()
                {
                    return Ok(AttrValue::IpAddr(cidr.network_addr()));
                }
                let ip: IpAddr = raw
                    .parse()
                    .map_err(|_| format!("invalid IP literal `{raw}` in `ip()`"))?;
                Ok(AttrValue::IpAddr(ip))
            }
            ExtFunction::Decimal => {
                let raw = expect_arg_str(&evaluated, 0, "decimal")?;
                let d = FixedDecimal::parse(raw).map_err(|e| e.to_string())?;
                Ok(AttrValue::Decimal(d))
            }
            ExtFunction::IsIpv4 => {
                let ip = expect_arg_ip(&evaluated, 0, "isIpv4")?;
                Ok(AttrValue::Bool(ip.is_ipv4()))
            }
            ExtFunction::IsIpv6 => {
                let ip = expect_arg_ip(&evaluated, 0, "isIpv6")?;
                Ok(AttrValue::Bool(ip.is_ipv6()))
            }
            ExtFunction::IsLoopback => {
                let ip = expect_arg_ip(&evaluated, 0, "isLoopback")?;
                Ok(AttrValue::Bool(ip.is_loopback()))
            }
            ExtFunction::IsMulticast => {
                let ip = expect_arg_ip(&evaluated, 0, "isMulticast")?;
                Ok(AttrValue::Bool(ip.is_multicast()))
            }
            ExtFunction::IsInRange => {
                let ip = expect_arg_ip(&evaluated, 0, "isInRange")?;
                let range_val = evaluated
                    .get(1)
                    .ok_or_else(|| "`isInRange` requires 1 range argument".to_string())?;
                let cidr = match range_val {
                    AttrValue::IpAddr(other_ip) => IpCidr::from_single_ip(*other_ip),
                    AttrValue::String(s) => IpCidr::parse(s).map_err(|e| e.to_string())?,
                    other => {
                        return Err(format!(
                            "`isInRange` expects IpAddr or CIDR String, got {}",
                            other.type_name()
                        ));
                    }
                };
                Ok(AttrValue::Bool(cidr.contains(ip)))
            }
            ExtFunction::Contains => {
                let receiver = evaluated
                    .first()
                    .ok_or_else(|| "`contains` missing receiver".to_string())?;
                let needle = evaluated
                    .get(1)
                    .ok_or_else(|| "`contains` requires 1 argument".to_string())?;
                match (receiver, needle) {
                    (AttrValue::Set(set), val) => Ok(AttrValue::Bool(set.contains(val))),
                    (AttrValue::String(hay), AttrValue::String(sub)) => {
                        Ok(AttrValue::Bool(hay.contains(sub.as_str())))
                    }
                    _ => Err(format!(
                        "`contains` unsupported for receiver {}",
                        receiver.type_name()
                    )),
                }
            }
            ExtFunction::ContainsAll => {
                let a = expect_arg_set(&evaluated, 0, "containsAll")?;
                let b = expect_arg_set(&evaluated, 1, "containsAll")?;
                Ok(AttrValue::Bool(b.is_subset(a)))
            }
            ExtFunction::ContainsAny => {
                let a = expect_arg_set(&evaluated, 0, "containsAny")?;
                let b = expect_arg_set(&evaluated, 1, "containsAny")?;
                Ok(AttrValue::Bool(!a.is_disjoint(b)))
            }
            ExtFunction::IsEmpty => {
                let receiver = evaluated
                    .first()
                    .ok_or_else(|| "`isEmpty` missing receiver".to_string())?;
                match receiver {
                    AttrValue::Set(s) => Ok(AttrValue::Bool(s.is_empty())),
                    AttrValue::String(s) => Ok(AttrValue::Bool(s.is_empty())),
                    other => Err(format!("`isEmpty` unsupported on {}", other.type_name())),
                }
            }
            ExtFunction::StartsWith => {
                let hay = expect_arg_str(&evaluated, 0, "startsWith")?;
                let pre = expect_arg_str(&evaluated, 1, "startsWith")?;
                Ok(AttrValue::Bool(hay.starts_with(pre)))
            }
            ExtFunction::EndsWith => {
                let hay = expect_arg_str(&evaluated, 0, "endsWith")?;
                let suf = expect_arg_str(&evaluated, 1, "endsWith")?;
                Ok(AttrValue::Bool(hay.ends_with(suf)))
            }
            ExtFunction::DecimalLessThan
            | ExtFunction::DecimalLessThanOrEqual
            | ExtFunction::DecimalGreaterThan
            | ExtFunction::DecimalGreaterThanOrEqual => {
                let a = expect_arg_decimal(&evaluated, 0, "decimalCompare")?;
                let b = expect_arg_decimal(&evaluated, 1, "decimalCompare")?;
                let ok = match func {
                    ExtFunction::DecimalLessThan => a < b,
                    ExtFunction::DecimalLessThanOrEqual => a <= b,
                    ExtFunction::DecimalGreaterThan => a > b,
                    ExtFunction::DecimalGreaterThanOrEqual => a >= b,
                    _ => unreachable!(),
                };
                Ok(AttrValue::Bool(ok))
            }
        }
    }
}

/// Builds a curated baseline zero-trust capability `PolicySet` for autonomous `aumn-agent` sessions.
pub fn builtin_agent_baseline_policies() -> PolicySet {
    let dsl = r#"
        @id("baseline-forbid-tainted-shell")
        @severity("critical")
        @advice("Untrusted tainted context may never execute shell commands without human approval")
        forbid(
            principal,
            action == Action::"shell.exec",
            resource
        ) when {
            context has untrusted_taint && context.untrusted_taint == true &&
            !(context has human_approved && context.human_approved == true)
        };

        @id("baseline-forbid-high-risk-shell")
        @severity("critical")
        @advice("Shell commands exceeding risk threshold 70 are blocked unless human approved")
        forbid(
            principal,
            action == Action::"shell.exec",
            resource
        ) when {
            context has shell_risk_score && context.shell_risk_score >= 70 &&
            !(context has human_approved && context.human_approved == true)
        };

        @id("baseline-forbid-metadata-ssrf")
        @severity("critical")
        @advice("Outbound HTTP requests targeting cloud metadata link-local addresses are strictly forbidden")
        forbid(
            principal,
            action == Action::"http.request",
            resource
        ) when {
            context has target_ip && context.target_ip.isInRange("169.254.0.0/16")
        };

        @id("baseline-forbid-secret-path-mutation")
        @severity("high")
        @advice("Direct modification of SSH, cloud credential, or git hook directories is forbidden")
        forbid(
            principal,
            action in [Action::"fs.write", Action::"fs.delete"],
            resource
        ) when {
            context has path && (
                context.path like "*/.ssh/*" ||
                context.path like "*/.aws/*" ||
                context.path like "*/.gnupg/*" ||
                context.path like "*/.git/hooks/*"
            )
        };
    "#;
    CedarParser::parse_policy_set(dsl).expect("built-in baseline Cedar policies must parse")
}

fn expect_arg_str<'a>(args: &'a [AttrValue], idx: usize, name: &str) -> Result<&'a str, String> {
    let val = args
        .get(idx)
        .ok_or_else(|| format!("`{name}` missing argument #{idx}"))?;
    val.as_str()
        .ok_or_else(|| format!("`{name}` argument #{idx} must be String, got {}", val.type_name()))
}

fn expect_arg_ip(args: &[AttrValue], idx: usize, name: &str) -> Result<IpAddr, String> {
    let val = args
        .get(idx)
        .ok_or_else(|| format!("`{name}` missing argument #{idx}"))?;
    val.as_ip()
        .ok_or_else(|| format!("`{name}` argument #{idx} must be IpAddr, got {}", val.type_name()))
}

fn expect_arg_decimal(args: &[AttrValue], idx: usize, name: &str) -> Result<FixedDecimal, String> {
    let val = args
        .get(idx)
        .ok_or_else(|| format!("`{name}` missing argument #{idx}"))?;
    val.as_decimal().ok_or_else(|| {
        format!(
            "`{name}` argument #{idx} must be Decimal, got {}",
            val.type_name()
        )
    })
}

fn expect_arg_set<'a>(
    args: &'a [AttrValue],
    idx: usize,
    name: &str,
) -> Result<&'a BTreeSet<AttrValue>, String> {
    let val = args
        .get(idx)
        .ok_or_else(|| format!("`{name}` missing argument #{idx}"))?;
    val.as_set()
        .ok_or_else(|| format!("`{name}` argument #{idx} must be Set, got {}", val.type_name()))
}
