//! Structured Argumentation & Claim-Rebuttal Graphs (`ClaimRebuttalTree`) — Dung's Grounded
//! 3-Valued Fixpoint Labelling (`Accepted` / `Rejected` / `Undecided`) and DF-QuAD Quantitative
//! Bipolar Belief Propagation over `Supports` & `Attacks` Relations.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::topology::AgentId;

/// Dialectical role of an argument node inside a [`ClaimRebuttalTree`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ArgumentNodeKind {
    /// Top-level thesis or candidate answer staked by a debater.
    RootClaim,
    /// Premise, citation, or proof step reinforcing a target node.
    SupportingEvidence,
    /// Direct counter-argument attacking the truth of a target node.
    Rebuttal,
    /// Methodological or warrant attack challenging the link of an argument.
    Undercut,
    /// Explicit acknowledgment conceding validity to an opposing point.
    Concession,
}

/// Directed dialectical polarity between two [`ArgumentNode`]s.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DialecticalRelation {
    /// Positive reinforcement (`source` strengthens `target`).
    Supports,
    /// Negative defeat (`source` attacks or undercuts `target`).
    Attacks,
}

/// Caminada's 3-valued labelling for Dung abstract argumentation frameworks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum GroundedLabel {
    /// Unattacked or defended against every attacker (`in`).
    Accepted,
    /// Attacked by at least one `Accepted` argument (`out`).
    Rejected,
    /// Involved in unresolved attack cycles (`undec`).
    Undecided,
}

/// Individual claim, evidence, rebuttal, or undercut node in [`ClaimRebuttalTree`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ArgumentNode {
    /// Unique identifier within the tree.
    pub node_id: String,
    /// Authoring debater agent ID.
    pub author_agent: AgentId,
    /// Structural node role.
    pub kind: ArgumentNodeKind,
    /// Natural-language claim or rebuttal statement.
    pub statement: String,
    /// Intrinsic base strength / prior credibility in `[0.0, 1.0]`.
    pub base_strength: f64,
    /// Debate round in which this node was introduced.
    pub round_index: usize,
}

/// Directed weighted dialectical edge `from_node -> target_node`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DialecticalEdge {
    /// Source (attacking or supporting) node ID.
    pub from_node: String,
    /// Target node ID being attacked or supported.
    pub target_node: String,
    /// Edge polarity (`Supports` or `Attacks`).
    pub relation: DialecticalRelation,
    /// Edge coupling weight in `(0.0, 1.0]`.
    pub weight: f64,
}

/// Complete dialectical evaluation report computed over a [`ClaimRebuttalTree`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArgumentEvaluation {
    /// Caminada 3-valued grounded extension label per node ID.
    pub grounded_labels: BTreeMap<String, GroundedLabel>,
    /// DF-QuAD quantitative bipolar posterior strength in `[0.0, 1.0]` per node ID.
    pub posterior_strengths: BTreeMap<String, f64>,
    /// Root claim IDs ranked descending by `(Accepted_first, posterior_strength)`.
    pub ranked_root_claims: Vec<(String, f64, GroundedLabel)>,
    /// Number of fixpoint iterations used by belief propagation.
    pub iterations_used: usize,
}

/// Structured bipolar argumentation graph tracking claims, evidence, rebuttals, and undercuts.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ClaimRebuttalTree {
    nodes: BTreeMap<String, ArgumentNode>,
    edges: Vec<DialecticalEdge>,
}

impl ClaimRebuttalTree {
    /// Creates an empty [`ClaimRebuttalTree`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Number of nodes in the argumentation graph.
    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    /// Number of directed support/attack edges in the graph.
    pub fn edge_count(&self) -> usize {
        self.edges.len()
    }

    /// Immutable reference to a node by ID.
    pub fn get_node(&self, node_id: &str) -> Option<&ArgumentNode> {
        self.nodes.get(node_id)
    }

    /// Iterates over all nodes in deterministic ID order.
    pub fn nodes(&self) -> impl Iterator<Item = &ArgumentNode> {
        self.nodes.values()
    }

    /// Inserts a root claim (`ArgumentNodeKind::RootClaim`) with no outgoing edge.
    pub fn add_root_claim(
        &mut self,
        node_id: impl Into<String>,
        author_agent: impl Into<String>,
        statement: impl Into<String>,
        base_strength: f64,
        round_index: usize,
    ) -> A2aResult<String> {
        let id = node_id.into();
        self.insert_node(ArgumentNode {
            node_id: id.clone(),
            author_agent: author_agent.into(),
            kind: ArgumentNodeKind::RootClaim,
            statement: statement.into(),
            base_strength: base_strength.clamp(0.0, 1.0),
            round_index,
        })?;
        Ok(id)
    }

    /// Inserts a child argument (`SupportingEvidence`, `Rebuttal`, `Undercut`, or `Concession`)
    /// linked to an existing `target_node_id`.
    pub fn add_linked_argument(
        &mut self,
        node: ArgumentNode,
        target_node_id: &str,
        weight: f64,
    ) -> A2aResult<()> {
        if !self.nodes.contains_key(target_node_id) {
            return Err(A2aError::Consensus(format!(
                "cannot link argument `{}` to non-existent target `{target_node_id}`",
                node.node_id
            )));
        }
        if node.node_id == target_node_id {
            return Err(A2aError::Consensus(format!(
                "self-referential argument edge on `{target_node_id}` is disallowed"
            )));
        }
        let relation = match node.kind {
            ArgumentNodeKind::SupportingEvidence | ArgumentNodeKind::Concession => {
                DialecticalRelation::Supports
            }
            ArgumentNodeKind::Rebuttal | ArgumentNodeKind::Undercut => DialecticalRelation::Attacks,
            ArgumentNodeKind::RootClaim => DialecticalRelation::Supports,
        };
        let from_id = node.node_id.clone();
        self.insert_node(node)?;
        self.edges.push(DialecticalEdge {
            from_node: from_id,
            target_node: target_node_id.to_owned(),
            relation,
            weight: weight.clamp(0.05, 1.0),
        });
        Ok(())
    }

    /// Adds an explicit cross-link (`Supports` or `Attacks`) between two existing nodes.
    pub fn add_edge(
        &mut self,
        from_node: &str,
        target_node: &str,
        relation: DialecticalRelation,
        weight: f64,
    ) -> A2aResult<()> {
        if !self.nodes.contains_key(from_node) || !self.nodes.contains_key(target_node) {
            return Err(A2aError::Consensus(format!(
                "both `{from_node}` and `{target_node}` must exist before adding dialectical edge"
            )));
        }
        self.edges.push(DialecticalEdge {
            from_node: from_node.to_owned(),
            target_node: target_node.to_owned(),
            relation,
            weight: weight.clamp(0.05, 1.0),
        });
        Ok(())
    }

    /// Returns all direct attacking nodes targeting `node_id` that have ZERO counter-attacks
    /// (`Rebuttal` or `Undercut`) directed against them — used to penalize dropped rebuttals!
    pub fn unanswered_attacks_on(&self, node_id: &str) -> Vec<&ArgumentNode> {
        let attacked_targets: BTreeSet<&str> = self
            .edges
            .iter()
            .filter(|e| e.relation == DialecticalRelation::Attacks)
            .map(|e| e.target_node.as_str())
            .collect();

        self.edges
            .iter()
            .filter(|e| e.relation == DialecticalRelation::Attacks && e.target_node == node_id)
            .filter(|e| !attacked_targets.contains(e.from_node.as_str()))
            .filter_map(|e| self.nodes.get(&e.from_node))
            .collect()
    }

    /// Solves both Dung's grounded 3-valued extension over the `Attacks` subgraph AND iterative
    /// DF-QuAD quantitative bipolar belief propagation (`damping`, `max_iters`), ranking all
    /// `RootClaim` nodes.
    pub fn evaluate(&self, max_iters: usize) -> ArgumentEvaluation {
        let grounded_labels = self.compute_grounded_extension();
        let (posterior_strengths, iterations_used) =
            self.propagate_df_quad_strengths(max_iters.max(4));

        let mut ranked_root_claims: Vec<(String, f64, GroundedLabel)> = self
            .nodes
            .values()
            .filter(|n| n.kind == ArgumentNodeKind::RootClaim)
            .map(|n| {
                let strength = posterior_strengths
                    .get(&n.node_id)
                    .copied()
                    .unwrap_or(n.base_strength);
                let label = grounded_labels
                    .get(&n.node_id)
                    .copied()
                    .unwrap_or(GroundedLabel::Undecided);
                (n.node_id.clone(), strength, label)
            })
            .collect();

        ranked_root_claims.sort_by(|a, b| {
            label_rank(b.2)
                .cmp(&label_rank(a.2))
                .then_with(|| {
                    b.1.partial_cmp(&a.1)
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
                .then_with(|| a.0.cmp(&b.0))
        });

        ArgumentEvaluation {
            grounded_labels,
            posterior_strengths,
            ranked_root_claims,
            iterations_used,
        }
    }

    fn insert_node(&mut self, node: ArgumentNode) -> A2aResult<()> {
        if node.node_id.trim().is_empty() {
            return Err(A2aError::Consensus(
                "argument node_id must not be empty".to_owned(),
            ));
        }
        if self.nodes.contains_key(&node.node_id) {
            return Err(A2aError::Consensus(format!(
                "duplicate argument node_id `{}`",
                node.node_id
            )));
        }
        self.nodes.insert(node.node_id.clone(), node);
        Ok(())
    }

    fn compute_grounded_extension(&self) -> BTreeMap<String, GroundedLabel> {
        let mut attackers_of: BTreeMap<&str, Vec<&str>> = BTreeMap::new();
        for id in self.nodes.keys() {
            attackers_of.insert(id.as_str(), Vec::new());
        }
        for edge in &self.edges {
            if edge.relation == DialecticalRelation::Attacks
                && let Some(list) = attackers_of.get_mut(edge.target_node.as_str())
            {
                list.push(edge.from_node.as_str());
            }
        }

        let mut labels: BTreeMap<String, GroundedLabel> = self
            .nodes
            .keys()
            .map(|k| (k.clone(), GroundedLabel::Undecided))
            .collect();

        loop {
            let mut changed = false;
            for (node_id, attackers) in &attackers_of {
                let current = labels[*node_id];
                if current != GroundedLabel::Undecided {
                    continue;
                }
                if attackers
                    .iter()
                    .any(|att| labels[*att] == GroundedLabel::Accepted)
                {
                    labels.insert((*node_id).to_owned(), GroundedLabel::Rejected);
                    changed = true;
                } else if attackers
                    .iter()
                    .all(|att| labels[*att] == GroundedLabel::Rejected)
                {
                    labels.insert((*node_id).to_owned(), GroundedLabel::Accepted);
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }

        labels
    }

    /// DF-QuAD (Discontinuity-Free Quantitative Argumentation Debate, Rago et al.) iterative solver:
    /// aggregates attackers `v_a = 1 - prod(1 - w_i * s_i)` and supporters `v_s = 1 - prod(1 - w_j * s_j)`,
    /// updating `C(v0, v_a, v_s)` smoothly toward fixpoint.
    fn propagate_df_quad_strengths(&self, max_iters: usize) -> (BTreeMap<String, f64>, usize) {
        let mut strengths: BTreeMap<String, f64> = self
            .nodes
            .iter()
            .map(|(id, n)| (id.clone(), n.base_strength.clamp(0.0, 1.0)))
            .collect();

        let mut incoming: BTreeMap<&str, Vec<&DialecticalEdge>> = BTreeMap::new();
        for id in self.nodes.keys() {
            incoming.insert(id.as_str(), Vec::new());
        }
        for edge in &self.edges {
            if let Some(list) = incoming.get_mut(edge.target_node.as_str()) {
                list.push(edge);
            }
        }

        let mut iters = 0_usize;
        for iter_idx in 0..max_iters {
            iters = iter_idx + 1;
            let mut max_delta = 0.0_f64;
            let mut next_strengths = strengths.clone();

            for (id, node) in &self.nodes {
                let edges_in = &incoming[id.as_str()];
                if edges_in.is_empty() {
                    continue;
                }
                let mut prod_not_attack = 1.0_f64;
                let mut prod_not_support = 1.0_f64;

                for e in edges_in {
                    let src_s = strengths.get(&e.from_node).copied().unwrap_or(0.5);
                    let effective = (e.weight * src_s).clamp(0.0, 1.0);
                    match e.relation {
                        DialecticalRelation::Attacks => {
                            prod_not_attack *= 1.0 - effective;
                        }
                        DialecticalRelation::Supports => {
                            prod_not_support *= 1.0 - effective;
                        }
                    }
                }

                let v_attack = (1.0 - prod_not_attack).clamp(0.0, 1.0);
                let v_support = (1.0 - prod_not_support).clamp(0.0, 1.0);
                let v0 = node.base_strength.clamp(0.0, 1.0);

                let target_val = if (v_attack - v_support).abs() <= 1e-12 {
                    v0
                } else if v_attack > v_support {
                    v0 - v0 * (v_attack - v_support)
                } else {
                    v0 + (1.0 - v0) * (v_support - v_attack)
                };

                let prev = strengths[id];
                let damped = (0.3 * prev + 0.7 * target_val).clamp(0.0, 1.0);
                max_delta = max_delta.max((damped - prev).abs());
                next_strengths.insert(id.clone(), damped);
            }

            strengths = next_strengths;
            if max_delta < 1e-5 {
                break;
            }
        }

        (strengths, iters)
    }
}

const fn label_rank(l: GroundedLabel) -> u8 {
    match l {
        GroundedLabel::Accepted => 2,
        GroundedLabel::Undecided => 1,
        GroundedLabel::Rejected => 0,
    }
}
