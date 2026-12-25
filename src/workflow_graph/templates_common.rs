use std::collections::BTreeMap;
use std::future::Future;
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::workflow_graph::error::{WorkflowError, WorkflowResult};

/// Structured tool invocation emitted by an agentic reasoning node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentToolCall {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: Value,
}

/// Structured result captured after invoking a tool on behalf of an agentic template.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AgentToolObservation {
    pub call_id: String,
    pub tool_name: String,
    pub succeeded: bool,
    pub output: Value,
}

/// One reasoning turn in a ReAct or Reflexion episodic trajectory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReasoningTurn {
    pub step: u32,
    pub thought: String,
    pub tool_calls: Vec<AgentToolCall>,
    pub observations: Vec<AgentToolObservation>,
}

/// Single step in a hierarchical Plan-and-Execute schedule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStepItem {
    pub step_id: String,
    pub instruction: String,
    pub completed: bool,
    pub result_summary: Option<String>,
}

/// Structured quality evaluation emitted by a critic/evaluator node.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct QualityCritique {
    pub attempt: u32,
    pub score: f64,
    pub passed: bool,
    pub defects: Vec<String>,
    pub improvement_advice: String,
}

/// Pluggable async model completion backend driving all 6 built-in agentic workflow templates.
#[async_trait]
pub trait TemplateModelBackend: Send + Sync {
    async fn generate_structured(
        &self,
        role: &str,
        prompt: &str,
        context: &Value,
    ) -> WorkflowResult<(Value, u64)>;
}

/// Pluggable async tool execution registry used by ReAct, Plan-and-Execute, and Research templates.
#[async_trait]
pub trait TemplateToolExecutor: Send + Sync {
    async fn execute_tool(&self, call: &AgentToolCall) -> WorkflowResult<AgentToolObservation>;
}

type ToolFn = Arc<
    dyn Fn(Value) -> std::pin::Pin<Box<dyn Future<Output = WorkflowResult<Value>> + Send>>
        + Send
        + Sync,
>;

/// In-memory async tool registry for agentic templates.
#[derive(Clone, Default)]
pub struct InMemoryTemplateTools {
    tools: BTreeMap<String, ToolFn>,
}

impl InMemoryTemplateTools {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn register<F, Fut>(&mut self, name: impl Into<String>, func: F) -> &mut Self
    where
        F: Fn(Value) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = WorkflowResult<Value>> + Send + 'static,
    {
        self.tools.insert(
            name.into(),
            Arc::new(move |args| Box::pin(func(args))),
        );
        self
    }
}

#[async_trait]
impl TemplateToolExecutor for InMemoryTemplateTools {
    async fn execute_tool(&self, call: &AgentToolCall) -> WorkflowResult<AgentToolObservation> {
        let Some(handler) = self.tools.get(&call.tool_name) else {
            return Ok(AgentToolObservation {
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                succeeded: false,
                output: json!({ "error": format!("unknown tool `{}`", call.tool_name) }),
            });
        };
        match handler(call.arguments.clone()).await {
            Ok(out) => Ok(AgentToolObservation {
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                succeeded: true,
                output: out,
            }),
            Err(err) => Ok(AgentToolObservation {
                call_id: call.call_id.clone(),
                tool_name: call.tool_name.clone(),
                succeeded: false,
                output: json!({ "error": err.to_string() }),
            }),
        }
    }
}

/// Deterministic rule-driven reference `TemplateModelBackend` enabling offline execution,
/// reproducible CI testing, and zero-network dry-runs across all 6 built-in agentic templates.
#[derive(Debug, Clone, Default)]
pub struct HeuristicTemplateBackend {
    pub tokens_per_call: u64,
}

impl HeuristicTemplateBackend {
    pub fn new() -> Self {
        Self {
            tokens_per_call: 64,
        }
    }
}

#[async_trait]
impl TemplateModelBackend for HeuristicTemplateBackend {
    async fn generate_structured(
        &self,
        role: &str,
        prompt: &str,
        context: &Value,
    ) -> WorkflowResult<(Value, u64)> {
        let out = match role {
            "react_reasoner" => {
                let step = context["step_count"].as_u64().unwrap_or(0);
                if step == 0 {
                    json!({
                        "thought": format!("Need empirical facts for `{prompt}`"),
                        "tool_calls": [{
                            "call_id": "call_1",
                            "tool_name": "lookup_fact",
                            "arguments": { "query": prompt }
                        }],
                        "final_answer": Value::Null,
                    })
                } else {
                    let obs = &context["last_observations"];
                    json!({
                        "thought": "Sufficient evidence gathered from tool observation",
                        "tool_calls": [],
                        "final_answer": format!("Resolved `{prompt}` via {obs}"),
                    })
                }
            }
            "planner" => json!({
                "steps": [
                    { "step_id": "p1", "instruction": format!("Gather requirements for {prompt}") },
                    { "step_id": "p2", "instruction": format!("Verify constraints for {prompt}") }
                ]
            }),
            "plan_executor" => {
                let sid = context["step_id"].as_str().unwrap_or("step");
                json!({
                    "summary": format!("Executed {sid}: {prompt}"),
                    "needs_replan": false
                })
            }
            "plan_synthesizer" => json!({
                "deliverable": format!("Completed plan for `{prompt}`: {}", context["completed_count"])
            }),
            "reflexion_actor" => {
                let attempt = context["attempt"].as_u64().unwrap_or(1);
                let advice = context["latest_reflection"].as_str().unwrap_or("");
                json!({
                    "draft": format!("Solution v{attempt} for `{prompt}` [applied:{advice}]")
                })
            }
            "reflexion_evaluator" => {
                let attempt = context["attempt"].as_u64().unwrap_or(1);
                let score = if attempt >= 2 { 0.92 } else { 0.55 };
                json!({
                    "score": score,
                    "defects": if attempt >= 2 { json!([]) } else { json!(["missing edge-case proof"]) },
                    "advice": "Add explicit boundary invariant verification"
                })
            }
            "research_decomposer" => json!({
                "sub_queries": [
                    format!("{prompt} :: architecture"),
                    format!("{prompt} :: fault_tolerance"),
                    format!("{prompt} :: benchmarks")
                ]
            }),
            "research_shard" => json!({
                "finding": format!("Verified evidence on `{prompt}`"),
                "citation": format!("cite://{}", prompt.replace(' ', "_")),
                "confidence": 0.88
            }),
            "research_synthesizer" => json!({
                "report": format!("Executive synthesis for `{prompt}` across {} sources", context["source_count"])
            }),
            "tree_expander" => {
                let depth = context["depth"].as_u64().unwrap_or(0);
                let parent_score = context["parent_score"].as_f64().unwrap_or(0.4);
                json!({
                    "candidates": [
                        {
                            "thought": format!("d{depth}_optA({prompt})"),
                            "heuristic": (parent_score + 0.28).min(0.99),
                            "is_solution": depth + 1 >= 2
                        },
                        {
                            "thought": format!("d{depth}_optB({prompt})"),
                            "heuristic": (parent_score + 0.10).min(0.85),
                            "is_solution": false
                        }
                    ]
                })
            }
            "debate_proponent" => {
                let round = context["round"].as_u64().unwrap_or(1);
                json!({
                    "claim": format!("Proponent R{round}: `{prompt}` maximizes durability and determinism"),
                    "evidence_strength": 0.86 + (round as f64 * 0.03)
                })
            }
            "debate_skeptic" => {
                let round = context["round"].as_u64().unwrap_or(1);
                json!({
                    "claim": format!("Skeptic R{round}: `{prompt}` must bound WAL write amplification"),
                    "evidence_strength": 0.81 + (round as f64 * 0.02)
                })
            }
            "debate_judge" => json!({
                "winner": "proponent_with_mitigations",
                "proponent_score": 8.9,
                "skeptic_score": 8.2,
                "verdict_synthesis": format!("Adopted `{prompt}` with WAL retention compaction safeguards")
            }),
            other => {
                return Err(WorkflowError::persistence(format!(
                    "unsupported heuristic template role `{other}`"
                )));
            }
        };
        Ok((out, self.tokens_per_call))
    }
}
