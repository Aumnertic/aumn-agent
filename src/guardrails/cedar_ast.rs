use std::collections::BTreeMap;
use std::fmt;

use serde::{Deserialize, Serialize};

use super::entity::{EntityError, EntityTypeName, EntityUid, FixedDecimal};

/// Unique identifier of a Cedar-inspired policy statement or linked template instance.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PolicyId(pub String);

impl PolicyId {
    pub fn new(id: impl Into<String>) -> Self {
        Self(id.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for PolicyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Declarative authorization effect (`permit` vs `forbid`, where `forbid` always overrides `permit`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PolicyEffect {
    Permit,
    Forbid,
}

impl fmt::Display for PolicyEffect {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Permit => write!(f, "permit"),
            Self::Forbid => write!(f, "forbid"),
        }
    }
}

/// Template slot identifier (`?principal` or `?resource`) for parameterized policy templates.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum SlotId {
    Principal,
    Resource,
}

impl fmt::Display for SlotId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Principal => write!(f, "?principal"),
            Self::Resource => write!(f, "?resource"),
        }
    }
}

/// Entity reference or template placeholder inside a policy header constraint.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum EntityOrSlot {
    Entity(EntityUid),
    Slot(SlotId),
}

impl EntityOrSlot {
    pub fn resolve<'a>(&'a self, bindings: &'a BTreeMap<SlotId, EntityUid>) -> Option<&'a EntityUid> {
        match self {
            Self::Entity(uid) => Some(uid),
            Self::Slot(slot) => bindings.get(slot),
        }
    }
}

/// Principal scope constraint in `permit(principal ..., action ..., resource ...)`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PrincipalConstraint {
    /// Unconstrained `principal`.
    Any,
    /// `principal == Namespace::Type::"id"` or `principal == ?principal`.
    Eq(EntityOrSlot),
    /// `principal in Namespace::Group::"admins"` or `principal in ?principal`.
    In(EntityOrSlot),
    /// `principal is Namespace::Agent`.
    Is(EntityTypeName),
    /// `principal is Namespace::Agent in Namespace::Team::"ops"`.
    IsIn(EntityTypeName, EntityOrSlot),
}

/// Action scope constraint in policy header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ActionConstraint {
    /// Unconstrained `action`.
    Any,
    /// `action == Action::"shell.exec"`.
    Eq(EntityUid),
    /// `action in Action::"read_group"` or `action in [Action::"a", Action::"b"]`.
    In(Vec<EntityUid>),
}

/// Resource scope constraint in policy header.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ResourceConstraint {
    /// Unconstrained `resource`.
    Any,
    /// `resource == Namespace::Repo::"aumn"` or `resource == ?resource`.
    Eq(EntityOrSlot),
    /// `resource in Namespace::Folder::"workspace"` or `resource in ?resource`.
    In(EntityOrSlot),
    /// `resource is Namespace::Secret`.
    Is(EntityTypeName),
    /// `resource is Namespace::File in Namespace::Folder::"workspace"`.
    IsIn(EntityTypeName, EntityOrSlot),
}

/// Built-in authorization request variables accessible inside `when` and `unless` expressions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum PolicyVar {
    Principal,
    Action,
    Resource,
    Context,
}

impl fmt::Display for PolicyVar {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Principal => write!(f, "principal"),
            Self::Action => write!(f, "action"),
            Self::Resource => write!(f, "resource"),
            Self::Context => write!(f, "context"),
        }
    }
}

/// Primitive literal inside a policy expression.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum LiteralValue {
    Bool(bool),
    Long(i64),
    String(String),
    EntityUid(EntityUid),
}

/// Unary expression operators.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum UnaryOp {
    Not,
    Neg,
}

/// Binary expression operators with Cedar-compatible short-circuit and arithmetic semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BinaryOp {
    Or,
    And,
    Eq,
    NotEq,
    Less,
    LessEq,
    Greater,
    GreaterEq,
    Add,
    Sub,
    Mul,
    In,
}

/// Pre-compiled Cedar `like` wildcard pattern (`*` matches 0+ chars, `\*` matches literal `*`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PatternAtom {
    Wildcard,
    Char(char),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WildcardPattern {
    raw: String,
    atoms: Vec<PatternAtom>,
}

impl WildcardPattern {
    pub fn new(raw: impl Into<String>, atoms: Vec<PatternAtom>) -> Self {
        Self {
            raw: raw.into(),
            atoms,
        }
    }

    pub fn from_unescaped_literal(literal: impl Into<String>) -> Self {
        let s = literal.into();
        let atoms = s.chars().map(PatternAtom::Char).collect();
        Self { raw: s, atoms }
    }

    pub fn raw(&self) -> &str {
        &self.raw
    }

    pub fn atoms(&self) -> &[PatternAtom] {
        &self.atoms
    }

    /// Evaluates wildcard glob match in `O(N * M)` worst-case and `O(N)` common-case without regex backtracking blowup.
    pub fn is_match(&self, text: &str) -> bool {
        let chars: Vec<char> = text.chars().collect();
        let mut p_idx = 0usize;
        let mut t_idx = 0usize;
        let mut star_idx: Option<usize> = None;
        let mut match_after_star = 0usize;

        while t_idx < chars.len() {
            if p_idx < self.atoms.len()
                && let PatternAtom::Char(expected) = self.atoms[p_idx]
                && expected == chars[t_idx]
            {
                p_idx += 1;
                t_idx += 1;
            } else if p_idx < self.atoms.len() && self.atoms[p_idx] == PatternAtom::Wildcard {
                star_idx = Some(p_idx);
                p_idx += 1;
                match_after_star = t_idx;
            } else if let Some(s_idx) = star_idx {
                p_idx = s_idx + 1;
                match_after_star += 1;
                t_idx = match_after_star;
            } else {
                return false;
            }
        }

        while p_idx < self.atoms.len() && self.atoms[p_idx] == PatternAtom::Wildcard {
            p_idx += 1;
        }
        p_idx == self.atoms.len()
    }
}

/// Extension and set/string method calls supported in Cedar expressions.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ExtFunction {
    /// `ip("10.0.0.1")` constructor.
    Ip,
    /// `decimal("12.34")` constructor.
    Decimal,
    /// `<ip>.isIpv4()`.
    IsIpv4,
    /// `<ip>.isIpv6()`.
    IsIpv6,
    /// `<ip>.isLoopback()`.
    IsLoopback,
    /// `<ip>.isMulticast()`.
    IsMulticast,
    /// `<ip>.isInRange(ip_or_cidr_str)`.
    IsInRange,
    /// `<set>.contains(elem)` or `<string>.contains(substr)`.
    Contains,
    /// `<set>.containsAll(other_set)`.
    ContainsAll,
    /// `<set>.containsAny(other_set)`.
    ContainsAny,
    /// `<set>.isEmpty()` or `<string>.isEmpty()`.
    IsEmpty,
    /// `<string>.startsWith(prefix)`.
    StartsWith,
    /// `<string>.endsWith(suffix)`.
    EndsWith,
    /// `<decimal>.lessThan(other)` / `<decimal>.lessThanOrEqual(other)` / `<decimal>.greaterThan(other)` / `<decimal>.greaterThanOrEqual(other)`.
    DecimalLessThan,
    DecimalLessThanOrEqual,
    DecimalGreaterThan,
    DecimalGreaterThanOrEqual,
}

/// Typed AST for Cedar-inspired boolean/value guard expressions.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expr {
    Literal(LiteralValue),
    Var(PolicyVar),
    Slot(SlotId),
    Unary {
        op: UnaryOp,
        expr: Box<Expr>,
    },
    Binary {
        op: BinaryOp,
        left: Box<Expr>,
        right: Box<Expr>,
    },
    IfThenElse {
        cond: Box<Expr>,
        then_branch: Box<Expr>,
        else_branch: Box<Expr>,
    },
    GetAttr {
        target: Box<Expr>,
        attr: String,
    },
    HasAttr {
        target: Box<Expr>,
        attr: String,
    },
    GetTag {
        target: Box<Expr>,
        tag: Box<Expr>,
    },
    HasTag {
        target: Box<Expr>,
        tag: Box<Expr>,
    },
    Like {
        target: Box<Expr>,
        pattern: WildcardPattern,
    },
    IsType {
        target: Box<Expr>,
        entity_type: EntityTypeName,
        in_entity: Option<Box<Expr>>,
    },
    SetLiteral(Vec<Expr>),
    RecordLiteral(Vec<(String, Expr)>),
    ExtCall {
        func: ExtFunction,
        args: Vec<Expr>,
    },
}

/// Condition guard polarity (`when { expr }` vs `unless { expr }`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ConditionKind {
    When,
    Unless,
}

/// Single `when` or `unless` block attached to a policy statement.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConditionClause {
    pub kind: ConditionKind,
    pub expr: Expr,
}

/// Metadata annotations (`@id("...")`, `@advice("...")`, `@severity("critical")`) preceding a policy.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyAnnotations {
    pub entries: BTreeMap<String, String>,
}

impl PolicyAnnotations {
    pub fn new() -> Self {
        Self {
            entries: BTreeMap::new(),
        }
    }

    pub fn insert(&mut self, key: impl Into<String>, val: impl Into<String>) {
        self.entries.insert(key.into(), val.into());
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.entries.get(key).map(String::as_str)
    }

    pub fn id(&self) -> Option<&str> {
        self.get("id")
    }

    pub fn advice(&self) -> Option<&str> {
        self.get("advice").or_else(|| self.get("reason"))
    }

    pub fn severity(&self) -> Option<&str> {
        self.get("severity")
    }
}

/// Complete parsed declarative policy or policy template.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyStatement {
    pub id: PolicyId,
    pub annotations: PolicyAnnotations,
    pub effect: PolicyEffect,
    pub principal: PrincipalConstraint,
    pub action: ActionConstraint,
    pub resource: ResourceConstraint,
    pub conditions: Vec<ConditionClause>,
}

impl PolicyStatement {
    /// Collects all unbound template slots (`?principal`, `?resource`) referenced by this statement.
    pub fn required_slots(&self) -> Vec<SlotId> {
        let mut slots = Vec::new();
        match &self.principal {
            PrincipalConstraint::Eq(EntityOrSlot::Slot(s))
            | PrincipalConstraint::In(EntityOrSlot::Slot(s))
            | PrincipalConstraint::IsIn(_, EntityOrSlot::Slot(s)) => {
                if !slots.contains(s) {
                    slots.push(*s);
                }
            }
            _ => {}
        }
        match &self.resource {
            ResourceConstraint::Eq(EntityOrSlot::Slot(s))
            | ResourceConstraint::In(EntityOrSlot::Slot(s))
            | ResourceConstraint::IsIn(_, EntityOrSlot::Slot(s)) => {
                if !slots.contains(s) {
                    slots.push(*s);
                }
            }
            _ => {}
        }
        for clause in &self.conditions {
            collect_expr_slots(&clause.expr, &mut slots);
        }
        slots
    }

    pub fn is_template(&self) -> bool {
        !self.required_slots().is_empty()
    }
}

/// Linked policy instantiating a parameterized template with concrete `EntityUid` slot bindings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicyTemplateLink {
    pub link_id: PolicyId,
    pub template_id: PolicyId,
    pub bindings: BTreeMap<SlotId, EntityUid>,
}

/// Ordered registry of static policies, templates, and instantiated template links.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PolicySet {
    policies: BTreeMap<PolicyId, PolicyStatement>,
    templates: BTreeMap<PolicyId, PolicyStatement>,
    links: BTreeMap<PolicyId, PolicyTemplateLink>,
}

impl PolicySet {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.policies.len() + self.links.len()
    }

    pub fn is_empty(&self) -> bool {
        self.policies.is_empty() && self.links.is_empty()
    }

    pub fn add_statement(&mut self, stmt: PolicyStatement) {
        if stmt.is_template() {
            self.templates.insert(stmt.id.clone(), stmt);
        } else {
            self.policies.insert(stmt.id.clone(), stmt);
        }
    }

    /// Instantiates a registered policy template with concrete entity bindings.
    pub fn link_template(
        &mut self,
        link_id: PolicyId,
        template_id: PolicyId,
        bindings: BTreeMap<SlotId, EntityUid>,
    ) -> Result<(), String> {
        let Some(tpl) = self.templates.get(&template_id) else {
            return Err(format!("unknown policy template `{template_id}`"));
        };
        for slot in tpl.required_slots() {
            if !bindings.contains_key(&slot) {
                return Err(format!(
                    "missing required binding for slot `{slot}` when linking `{template_id}`"
                ));
            }
        }
        if self.policies.contains_key(&link_id) || self.links.contains_key(&link_id) {
            return Err(format!("duplicate policy/link ID `{link_id}`"));
        }
        self.links.insert(
            link_id.clone(),
            PolicyTemplateLink {
                link_id,
                template_id,
                bindings,
            },
        );
        Ok(())
    }

    pub fn static_policies(&self) -> impl Iterator<Item = &PolicyStatement> {
        self.policies.values()
    }

    pub fn templates(&self) -> impl Iterator<Item = &PolicyStatement> {
        self.templates.values()
    }

    pub fn links(&self) -> impl Iterator<Item = &PolicyTemplateLink> {
        self.links.values()
    }

    pub fn get_policy(&self, id: &PolicyId) -> Option<&PolicyStatement> {
        self.policies.get(id)
    }

    pub fn get_template(&self, id: &PolicyId) -> Option<&PolicyStatement> {
        self.templates.get(id)
    }

    pub fn validate_decimals(&self) -> Result<(), EntityError> {
        for stmt in self.policies.values().chain(self.templates.values()) {
            for cond in &stmt.conditions {
                validate_expr_decimals(&cond.expr)?;
            }
        }
        Ok(())
    }
}

fn collect_expr_slots(expr: &Expr, out: &mut Vec<SlotId>) {
    match expr {
        Expr::Slot(slot) => {
            if !out.contains(slot) {
                out.push(*slot);
            }
        }
        Expr::Literal(_) | Expr::Var(_) => {}
        Expr::Unary { expr: inner, .. }
        | Expr::GetAttr { target: inner, .. }
        | Expr::HasAttr { target: inner, .. }
        | Expr::Like { target: inner, .. } => collect_expr_slots(inner, out),
        Expr::IsType {
            target, in_entity, ..
        } => {
            collect_expr_slots(target, out);
            if let Some(in_e) = in_entity {
                collect_expr_slots(in_e, out);
            }
        }
        Expr::Binary { left, right, .. }
        | Expr::GetTag {
            target: left,
            tag: right,
        }
        | Expr::HasTag {
            target: left,
            tag: right,
        } => {
            collect_expr_slots(left, out);
            collect_expr_slots(right, out);
        }
        Expr::IfThenElse {
            cond,
            then_branch,
            else_branch,
        } => {
            collect_expr_slots(cond, out);
            collect_expr_slots(then_branch, out);
            collect_expr_slots(else_branch, out);
        }
        Expr::SetLiteral(items) | Expr::ExtCall { args: items, .. } => {
            for item in items {
                collect_expr_slots(item, out);
            }
        }
        Expr::RecordLiteral(fields) => {
            for (_, v) in fields {
                collect_expr_slots(v, out);
            }
        }
    }
}

fn validate_expr_decimals(expr: &Expr) -> Result<(), EntityError> {
    if let Expr::ExtCall {
        func: ExtFunction::Decimal,
        args,
    } = expr
        && let Some(Expr::Literal(LiteralValue::String(s))) = args.first()
    {
        FixedDecimal::parse(s)?;
    }
    Ok(())
}
