use std::collections::{BTreeMap, BTreeSet, VecDeque};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::eval_suite::error::{EvalErrorCode, EvalResult, EvalSuiteError};
use crate::eval_suite::grader::{CriterionScore, GradeResult, Grader, GradingContext};
use crate::eval_suite::transcript::ToolCallRecord;

/// Predicate matched against a tool call's JSON arguments.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ArgPredicate {
    JsonPointerEquals { pointer: String, expected: Value },
    JsonPointerContains { pointer: String, substring: String },
    JsonPointerRegex { pointer: String, pattern: String },
    SerializedContains { substring: String },
}

impl ArgPredicate {
    pub fn matches(&self, args: &Value) -> bool {
        match self {
            Self::JsonPointerEquals { pointer, expected } => {
                resolve_field(args, pointer) == Some(expected)
            }
            Self::JsonPointerContains { pointer, substring } => resolve_field(args, pointer)
                .and_then(Value::as_str)
                .is_some_and(|s| s.contains(substring)),
            Self::JsonPointerRegex { pointer, pattern } => {
                let Ok(re) = Regex::new(pattern) else {
                    return false;
                };
                resolve_field(args, pointer)
                    .and_then(Value::as_str)
                    .is_some_and(|s| re.is_match(s))
            }
            Self::SerializedContains { substring } => args.to_string().contains(substring),
        }
    }
}

fn resolve_field<'a>(args: &'a Value, pointer_or_key: &str) -> Option<&'a Value> {
    if pointer_or_key.starts_with('/') {
        args.pointer(pointer_or_key)
    } else {
        args.get(pointer_or_key)
    }
}

/// Expected tool step node inside a sequence or partial-order DAG trajectory specification.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrajectoryStepNode {
    pub node_id: String,
    pub tool_name: String,
    #[serde(default)]
    pub predicates: Vec<ArgPredicate>,
    #[serde(default = "default_true")]
    pub require_ok: bool,
}

fn default_true() -> bool {
    true
}

impl TrajectoryStepNode {
    pub fn new(node_id: impl Into<String>, tool_name: impl Into<String>) -> Self {
        Self {
            node_id: node_id.into(),
            tool_name: tool_name.into(),
            predicates: Vec::new(),
            require_ok: true,
        }
    }

    pub fn with_predicate(mut self, pred: ArgPredicate) -> Self {
        self.predicates.push(pred);
        self
    }

    pub fn matches_call(&self, call: &ToolCallRecord) -> bool {
        if call.tool_name != self.tool_name {
            return false;
        }
        if self.require_ok && !call.response.ok {
            return false;
        }
        self.predicates.iter().all(|p| p.matches(&call.arguments))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SequenceMatchMode {
    ExactSequence,
    OrderedSubsequence,
    UnorderedMultiset,
}

/// Linear sequence / subsequence / multiset tool-call trajectory matcher.
#[derive(Debug, Clone)]
pub struct ToolSequenceGrader {
    pub name: String,
    pub expected_steps: Vec<TrajectoryStepNode>,
    pub mode: SequenceMatchMode,
    pub forbidden_tools: BTreeSet<String>,
}

impl ToolSequenceGrader {
    pub fn new(
        name: impl Into<String>,
        expected_steps: Vec<TrajectoryStepNode>,
        mode: SequenceMatchMode,
    ) -> Self {
        Self {
            name: name.into(),
            expected_steps,
            mode,
            forbidden_tools: BTreeSet::new(),
        }
    }

    pub fn with_forbidden_tools(
        mut self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.forbidden_tools = tools.into_iter().map(Into::into).collect();
        self
    }
}

impl Grader for ToolSequenceGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let Some(transcript) = &ctx.transcript else {
            return Err(EvalSuiteError::Grader {
                grader: self.name.clone(),
                code: EvalErrorCode::GraderEvaluationFailed,
                reason: "ToolSequenceGrader requires a TrajectoryTranscript in GradingContext"
                    .to_string(),
            });
        };
        let calls = transcript.all_tool_calls();

        for call in &calls {
            if self.forbidden_tools.contains(&call.tool_name) {
                return Ok(GradeResult::fail(
                    &self.name,
                    0.0,
                    format!("trajectory invoked forbidden tool `{}`", call.tool_name),
                ));
            }
        }

        if self.expected_steps.is_empty() {
            let ok = self.mode != SequenceMatchMode::ExactSequence || calls.is_empty();
            return if ok {
                Ok(GradeResult::pass(&self.name, 1.0, "empty sequence expectation satisfied"))
            } else {
                Ok(GradeResult::fail(
                    &self.name,
                    0.0,
                    format!("expected 0 tool calls, got {}", calls.len()),
                ))
            };
        }

        match self.mode {
            SequenceMatchMode::ExactSequence => {
                let matched = self
                    .expected_steps
                    .iter()
                    .zip(calls.iter())
                    .filter(|(exp, actual)| exp.matches_call(actual))
                    .count();
                if calls.len() == self.expected_steps.len() && matched == self.expected_steps.len()
                {
                    Ok(GradeResult::pass(
                        &self.name,
                        1.0,
                        format!("exact sequence of {} tool calls matched", calls.len()),
                    ))
                } else {
                    let denom = self.expected_steps.len().max(calls.len()).max(1) as f64;
                    Ok(GradeResult::fail(
                        &self.name,
                        (matched as f64 / denom).clamp(0.0, 0.95),
                        format!(
                            "exact sequence mismatch: expected {} steps, observed {} calls ({matched} positional matches)",
                            self.expected_steps.len(),
                            calls.len()
                        ),
                    ))
                }
            }
            SequenceMatchMode::OrderedSubsequence => {
                let mut exp_idx = 0usize;
                for call in &calls {
                    if exp_idx < self.expected_steps.len()
                        && self.expected_steps[exp_idx].matches_call(call)
                    {
                        exp_idx += 1;
                    }
                }
                let ratio = exp_idx as f64 / self.expected_steps.len() as f64;
                if exp_idx == self.expected_steps.len() {
                    Ok(GradeResult::pass(
                        &self.name,
                        1.0,
                        format!("ordered subsequence matched all {} steps", exp_idx),
                    ))
                } else {
                    let next_missing = &self.expected_steps[exp_idx].node_id;
                    Ok(GradeResult::fail(
                        &self.name,
                        ratio,
                        format!(
                            "subsequence matched {exp_idx}/{} steps; stalled waiting for `{next_missing}`",
                            self.expected_steps.len()
                        ),
                    ))
                }
            }
            SequenceMatchMode::UnorderedMultiset => {
                let mut used = vec![false; calls.len()];
                let mut matched = 0usize;
                for step in &self.expected_steps {
                    if let Some((idx, _)) = calls
                        .iter()
                        .enumerate()
                        .find(|(i, c)| !used[*i] && step.matches_call(c))
                    {
                        used[idx] = true;
                        matched += 1;
                    }
                }
                let ratio = matched as f64 / self.expected_steps.len() as f64;
                if matched == self.expected_steps.len() {
                    Ok(GradeResult::pass(
                        &self.name,
                        1.0,
                        format!("all {} required tool calls present", matched),
                    ))
                } else {
                    Ok(GradeResult::fail(
                        &self.name,
                        ratio,
                        format!("matched {matched}/{} required tool calls", self.expected_steps.len()),
                    ))
                }
            }
        }
    }
}

/// Partial-order DAG trajectory grader verifying topological precedence (`before -> after`) while allowing parallel branches in any order.
#[derive(Debug, Clone)]
pub struct TrajectoryDagGrader {
    pub name: String,
    nodes: Vec<TrajectoryStepNode>,
    node_index: BTreeMap<String, usize>,
    /// Directed edges `(u_idx, v_idx)` requiring `call_pos[u_idx] < call_pos[v_idx]`.
    edges: Vec<(usize, usize)>,
    topological_order: Vec<usize>,
    forbidden_tools: BTreeSet<String>,
    penalize_redundant_failures: bool,
}

impl TrajectoryDagGrader {
    pub fn new(
        name: impl Into<String>,
        nodes: Vec<TrajectoryStepNode>,
        precedence_edges: &[(String, String)],
    ) -> EvalResult<Self> {
        let name = name.into();
        let mut node_index = BTreeMap::new();
        for (idx, n) in nodes.iter().enumerate() {
            if node_index.insert(n.node_id.clone(), idx).is_some() {
                return Err(EvalSuiteError::Grader {
                    grader: name,
                    code: EvalErrorCode::DuplicateIdentifier,
                    reason: format!("duplicate DAG node_id `{}`", n.node_id),
                });
            }
        }

        let mut edges = Vec::with_capacity(precedence_edges.len());
        let mut indegree = vec![0usize; nodes.len()];
        let mut adj = vec![Vec::new(); nodes.len()];

        for (from_id, to_id) in precedence_edges {
            let Some(&u) = node_index.get(from_id) else {
                return Err(EvalSuiteError::Grader {
                    grader: name,
                    code: EvalErrorCode::GraderInvalidConfig,
                    reason: format!("DAG edge references unknown source node `{from_id}`"),
                });
            };
            let Some(&v) = node_index.get(to_id) else {
                return Err(EvalSuiteError::Grader {
                    grader: name,
                    code: EvalErrorCode::GraderInvalidConfig,
                    reason: format!("DAG edge references unknown target node `{to_id}`"),
                });
            };
            edges.push((u, v));
            adj[u].push(v);
            indegree[v] += 1;
        }

        // Kahn's topological sort to reject cyclic trajectory specifications at construction.
        let mut queue: VecDeque<usize> = indegree
            .iter()
            .enumerate()
            .filter_map(|(i, &deg)| (deg == 0).then_some(i))
            .collect();
        let mut topo = Vec::with_capacity(nodes.len());
        while let Some(u) = queue.pop_front() {
            topo.push(u);
            for &v in &adj[u] {
                indegree[v] -= 1;
                if indegree[v] == 0 {
                    queue.push_back(v);
                }
            }
        }

        if topo.len() != nodes.len() {
            return Err(EvalSuiteError::Grader {
                grader: name,
                code: EvalErrorCode::GraderInvalidConfig,
                reason: "trajectory precedence graph contains a cycle".to_string(),
            });
        }

        Ok(Self {
            name,
            nodes,
            node_index,
            edges,
            topological_order: topo,
            forbidden_tools: BTreeSet::new(),
            penalize_redundant_failures: true,
        })
    }

    pub fn with_forbidden_tools(
        mut self,
        tools: impl IntoIterator<Item = impl Into<String>>,
    ) -> Self {
        self.forbidden_tools = tools.into_iter().map(Into::into).collect();
        self
    }

    pub fn node_count(&self) -> usize {
        self.nodes.len()
    }

    pub fn has_node(&self, node_id: &str) -> bool {
        self.node_index.contains_key(node_id)
    }
}

impl Grader for TrajectoryDagGrader {
    fn name(&self) -> &str {
        &self.name
    }

    fn grade(&self, ctx: &GradingContext) -> EvalResult<GradeResult> {
        let Some(transcript) = &ctx.transcript else {
            return Err(EvalSuiteError::Grader {
                grader: self.name.clone(),
                code: EvalErrorCode::GraderEvaluationFailed,
                reason: "TrajectoryDagGrader requires a TrajectoryTranscript".to_string(),
            });
        };
        let calls = transcript.all_tool_calls();

        for call in &calls {
            if self.forbidden_tools.contains(&call.tool_name) {
                return Ok(GradeResult::fail(
                    &self.name,
                    0.0,
                    format!("trajectory invoked forbidden tool `{}`", call.tool_name),
                ));
            }
        }

        if self.nodes.is_empty() {
            return Ok(GradeResult::pass(&self.name, 1.0, "empty trajectory DAG satisfied"));
        }

        // Candidate call positions matching each DAG node.
        let candidates: Vec<Vec<usize>> = self
            .nodes
            .iter()
            .map(|node| {
                calls
                    .iter()
                    .enumerate()
                    .filter_map(|(pos, call)| node.matches_call(call).then_some(pos))
                    .collect()
            })
            .collect();

        // Backtracking assignment along topological order enforcing injective positions & precedence edges.
        let mut assignment: Vec<Option<usize>> = vec![None; self.nodes.len()];
        let mut used_calls = vec![false; calls.len()];
        let solved = solve_dag_assignment(
            0,
            &self.topological_order,
            &candidates,
            &self.edges,
            &mut assignment,
            &mut used_calls,
        );

        let individually_matched = candidates.iter().filter(|c| !c.is_empty()).count();
        let failed_calls = calls.iter().filter(|c| !c.response.ok).count();
        let retry_penalty = if self.penalize_redundant_failures && failed_calls > 0 {
            (failed_calls as f64 * 0.05).min(0.25)
        } else {
            0.0
        };

        let breakdown: Vec<CriterionScore> = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let matched_pos = assignment[i].or_else(|| candidates[i].first().copied());
                CriterionScore {
                    criterion_id: n.node_id.clone(),
                    score: if matched_pos.is_some() { 1.0 } else { 0.0 },
                    weight: 1.0,
                    passed: assignment[i].is_some(),
                    explanation: match matched_pos {
                        Some(p) => format!("matched tool `{}` at call #{p}", n.tool_name),
                        None => format!("no matching call found for `{}`", n.tool_name),
                    },
                }
            })
            .collect();

        if solved {
            let score = (1.0 - retry_penalty).clamp(0.5, 1.0);
            Ok(GradeResult::pass(
                &self.name,
                score,
                format!(
                    "all {} DAG nodes and {} precedence edges satisfied",
                    self.nodes.len(),
                    self.edges.len()
                ),
            )
            .with_breakdown(breakdown))
        } else {
            let partial = (individually_matched as f64 / self.nodes.len() as f64) * 0.7;
            Ok(GradeResult::fail(
                &self.name,
                (partial - retry_penalty).clamp(0.0, 0.8),
                format!(
                    "DAG partial-order satisfaction failed ({individually_matched}/{} individual node matches)",
                    self.nodes.len()
                ),
            )
            .with_breakdown(breakdown))
        }
    }
}

fn solve_dag_assignment(
    topo_cursor: usize,
    topo_order: &[usize],
    candidates: &[Vec<usize>],
    edges: &[(usize, usize)],
    assignment: &mut [Option<usize>],
    used_calls: &mut [bool],
) -> bool {
    if topo_cursor == topo_order.len() {
        return true;
    }
    let node_idx = topo_order[topo_cursor];
    let min_pos = edges
        .iter()
        .filter(|(_, v)| *v == node_idx)
        .filter_map(|(u, _)| assignment[*u].map(|p| p + 1))
        .max()
        .unwrap_or(0);

    for &cand_pos in &candidates[node_idx] {
        if cand_pos < min_pos || used_calls[cand_pos] {
            continue;
        }
        assignment[node_idx] = Some(cand_pos);
        used_calls[cand_pos] = true;
        if solve_dag_assignment(
            topo_cursor + 1,
            topo_order,
            candidates,
            edges,
            assignment,
            used_calls,
        ) {
            return true;
        }
        used_calls[cand_pos] = false;
        assignment[node_idx] = None;
    }
    false
}
