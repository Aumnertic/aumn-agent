use std::collections::BTreeMap;
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::task::JoinSet;

use crate::workflow_graph::channels::{ListDedupPolicy, MapMergePolicy};
use crate::workflow_graph::error::WorkflowResult;
use crate::workflow_graph::graph::{CompiledGraph, StateGraph};
use crate::workflow_graph::registry::NodeExecutionOutput;
use crate::workflow_graph::templates_common::{
    AgentToolCall, AgentToolObservation, PlanStepItem, QualityCritique, ReasoningTurn,
    TemplateModelBackend, TemplateToolExecutor,
};
use crate::workflow_graph::types::{NodeMetadata, TypedState};

// ============================================================================
// TEMPLATE 1: ReAct (Reason + Act Tool-Calling Agent Loop)
// ============================================================================

/// Strongly-typed workflow state for the built-in ReAct agentic loop template.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReActWorkflowState {
    pub query: String,
    pub step_count: u32,
    pub max_steps: u32,
    pub latest_thought: String,
    pub pending_tool_calls: Vec<AgentToolCall>,
    pub last_observations: Vec<AgentToolObservation>,
    pub trajectory: Vec<ReasoningTurn>,
    pub final_answer: Option<String>,
}

impl ReActWorkflowState {
    pub fn new(query: impl Into<String>, max_steps: u32) -> Self {
        Self {
            query: query.into(),
            max_steps: max_steps.max(1),
            ..Self::default()
        }
    }
}

/// Compiler for the built-in ReAct (`reason -> act_tools -> reason -> finalize`) workflow template.
pub struct ReActWorkflowTemplate;

impl ReActWorkflowTemplate {
    pub fn build(
        model: Arc<dyn TemplateModelBackend>,
        tools: Arc<dyn TemplateToolExecutor>,
    ) -> WorkflowResult<CompiledGraph<ReActWorkflowState>> {
        let mut g = StateGraph::<ReActWorkflowState>::new("template_react_agent")?;
        g.add_append_list_channel("trajectory", ListDedupPolicy::None, None)?;

        let model_reason = Arc::clone(&model);
        g.add_raw_node("reason", NodeMetadata::new().with_tag("llm"), move |req| {
            let m = Arc::clone(&model_reason);
            async move {
                let before: ReActWorkflowState = req.project_state()?;
                let mut after = before.clone();
                let ctx = json!({
                    "step_count": before.step_count,
                    "last_observations": before.last_observations,
                });
                let (resp, toks) = m
                    .generate_structured("react_reasoner", &before.query, &ctx)
                    .await?;

                after.step_count += 1;
                after.latest_thought = resp["thought"]
                    .as_str()
                    .unwrap_or("reasoning")
                    .to_owned();
                after.pending_tool_calls = serde_json::from_value(
                    resp.get("tool_calls").cloned().unwrap_or_else(|| json!([])),
                )
                .unwrap_or_default();

                if let Some(ans) = resp.get("final_answer").and_then(Value::as_str) {
                    after.final_answer = Some(ans.to_owned());
                } else if after.step_count >= after.max_steps.max(1)
                    && after.pending_tool_calls.is_empty()
                {
                    after.final_answer = Some(format!(
                        "Max ReAct steps ({}) reached: {}",
                        after.max_steps, after.latest_thought
                    ));
                }

                let mut patch = ReActWorkflowState::diff_patch(&before, &after)?;
                // trajectory uses AppendListChannel so emit only the newly added turn!
                patch.updates.remove(&crate::workflow_graph::types::ChannelKey::new("trajectory")?);
                if after.final_answer.is_some() {
                    let final_turn = ReasoningTurn {
                        step: after.step_count,
                        thought: after.latest_thought.clone(),
                        tool_calls: Vec::new(),
                        observations: after.last_observations.clone(),
                    };
                    patch = patch.set("trajectory", vec![final_turn])?;
                }
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
            }
        })?;

        g.add_raw_node(
            "act_tools",
            NodeMetadata::new().with_tag("tool_dispatch"),
            move |req| {
                let tool_exec = Arc::clone(&tools);
                async move {
                    let before: ReActWorkflowState = req.project_state()?;
                    let calls = before.pending_tool_calls.clone();
                    let mut join_set = JoinSet::new();
                    for (idx, call) in calls.iter().cloned().enumerate() {
                        let t = Arc::clone(&tool_exec);
                        join_set.spawn(async move {
                            let obs = t.execute_tool(&call).await?;
                            Ok::<(usize, AgentToolObservation), crate::workflow_graph::error::WorkflowError>((idx, obs))
                        });
                    }

                    let mut indexed = BTreeMap::new();
                    while let Some(joined) = join_set.join_next().await {
                        let (idx, obs) = joined.map_err(|e| {
                            crate::workflow_graph::error::WorkflowError::persistence(
                                e.to_string(),
                            )
                        })??;
                        indexed.insert(idx, obs);
                    }
                    let observations: Vec<AgentToolObservation> = indexed.into_values().collect();
                    let turn = ReasoningTurn {
                        step: before.step_count,
                        thought: before.latest_thought.clone(),
                        tool_calls: calls,
                        observations: observations.clone(),
                    };

                    let patch = crate::workflow_graph::types::StatePatch::new()
                        .set("pending_tool_calls", Vec::<AgentToolCall>::new())?
                        .set("last_observations", observations)?
                        .set("trajectory", vec![turn])?;
                    Ok(NodeExecutionOutput::from_patch(patch))
                }
            },
        )?;

        g.add_node("finalize", |mut st, _req| async move {
            if st.final_answer.is_none() {
                st.final_answer = Some(format!("Fallback synthesis: {}", st.latest_thought));
            }
            Ok(st)
        })?;

        g.add_entry_edge("reason")?
            .add_conditional_edges(
                "reason",
                |st: &ReActWorkflowState| {
                    if st.final_answer.is_some() {
                        Ok("done")
                    } else if !st.pending_tool_calls.is_empty()
                        && st.step_count <= st.max_steps.max(1)
                    {
                        Ok("call_tools")
                    } else {
                        Ok("fallback")
                    }
                },
                [
                    ("call_tools", "act_tools"),
                    ("fallback", "finalize"),
                    ("done", "__end__"),
                ],
            )?
            .add_edge("act_tools", "reason")?
            .add_finish_edge("finalize")?;

        g.compile()
    }
}

// ============================================================================
// TEMPLATE 2: Plan-and-Execute (Hierarchical Planner -> Executor -> Replanner)
// ============================================================================

/// Strongly-typed state for the built-in Plan-and-Execute hierarchical workflow template.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct PlanAndExecuteState {
    pub objective: String,
    pub plan: Vec<PlanStepItem>,
    pub cursor: usize,
    pub replan_count: u32,
    pub max_replans: u32,
    pub needs_replan: bool,
    pub step_artifacts: BTreeMap<String, Value>,
    pub final_deliverable: Option<String>,
}

impl PlanAndExecuteState {
    pub fn new(objective: impl Into<String>) -> Self {
        Self {
            objective: objective.into(),
            max_replans: 2,
            ..Self::default()
        }
    }
}

/// Compiler for the built-in Plan-and-Execute (`plan -> execute_step -> replan_gate -> synthesize`) template.
pub struct PlanAndExecuteWorkflowTemplate;

impl PlanAndExecuteWorkflowTemplate {
    pub fn build(
        model: Arc<dyn TemplateModelBackend>,
    ) -> WorkflowResult<CompiledGraph<PlanAndExecuteState>> {
        let mut g = StateGraph::<PlanAndExecuteState>::new("template_plan_and_execute")?;
        g.add_merge_map_channel("step_artifacts", MapMergePolicy::ShallowOverwrite)?;

        let m_plan = Arc::clone(&model);
        g.add_raw_node("create_plan", NodeMetadata::new().with_tag("planner"), move |req| {
            let m = Arc::clone(&m_plan);
            async move {
                let before: PlanAndExecuteState = req.project_state()?;
                let mut after = before.clone();
                let (resp, toks) = m
                    .generate_structured(
                        "planner",
                        &before.objective,
                        &json!({ "replan_count": before.replan_count }),
                    )
                    .await?;

                let mut steps = Vec::new();
                if let Some(arr) = resp["steps"].as_array() {
                    for item in arr {
                        steps.push(PlanStepItem {
                            step_id: item["step_id"].as_str().unwrap_or("s0").to_owned(),
                            instruction: item["instruction"].as_str().unwrap_or("").to_owned(),
                            completed: false,
                            result_summary: None,
                        });
                    }
                }
                after.plan = steps;
                after.cursor = 0;
                after.needs_replan = false;
                let mut patch = PlanAndExecuteState::diff_patch(&before, &after)?;
                patch
                    .updates
                    .remove(&crate::workflow_graph::types::ChannelKey::new("step_artifacts")?);
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
            }
        })?;

        let m_exec = Arc::clone(&model);
        g.add_raw_node("execute_step", NodeMetadata::new().with_tag("executor"), move |req| {
            let m = Arc::clone(&m_exec);
            async move {
                let before: PlanAndExecuteState = req.project_state()?;
                let mut after = before.clone();
                let Some(current_item) = after.plan.get(after.cursor).cloned() else {
                    return Ok(NodeExecutionOutput::empty());
                };

                let (resp, toks) = m
                    .generate_structured(
                        "plan_executor",
                        &current_item.instruction,
                        &json!({ "step_id": current_item.step_id, "cursor": after.cursor }),
                    )
                    .await?;

                let summary = resp["summary"].as_str().unwrap_or("done").to_owned();
                let wants_replan = resp["needs_replan"].as_bool().unwrap_or(false);
                if let Some(slot) = after.plan.get_mut(after.cursor) {
                    slot.completed = true;
                    slot.result_summary = Some(summary.clone());
                }
                after.cursor += 1;
                after.needs_replan = wants_replan && after.replan_count < after.max_replans;
                if after.needs_replan {
                    after.replan_count += 1;
                }

                let mut patch = PlanAndExecuteState::diff_patch(&before, &after)?;
                patch.insert_raw(
                    crate::workflow_graph::types::ChannelKey::new("step_artifacts")?,
                    json!({ current_item.step_id: summary }),
                );
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
            }
        })?;

        let m_synth = Arc::clone(&model);
        g.add_raw_node("synthesize", NodeMetadata::new().with_tag("synthesizer"), move |req| {
            let m = Arc::clone(&m_synth);
            async move {
                let before: PlanAndExecuteState = req.project_state()?;
                let completed_count = before.plan.iter().filter(|s| s.completed).count();
                let (resp, toks) = m
                    .generate_structured(
                        "plan_synthesizer",
                        &before.objective,
                        &json!({
                            "completed_count": completed_count,
                            "artifacts": before.step_artifacts,
                        }),
                    )
                    .await?;
                let deliverable = resp["deliverable"]
                    .as_str()
                    .unwrap_or("completed")
                    .to_owned();
                let patch = crate::workflow_graph::types::StatePatch::new()
                    .set("final_deliverable", Some(deliverable))?;
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
            }
        })?;

        g.add_entry_edge("create_plan")?
            .add_edge("create_plan", "execute_step")?
            .add_conditional_edges(
                "execute_step",
                |st: &PlanAndExecuteState| {
                    if st.needs_replan {
                        Ok("replan")
                    } else if st.cursor < st.plan.len() {
                        Ok("next_step")
                    } else {
                        Ok("finish_plan")
                    }
                },
                [
                    ("replan", "create_plan"),
                    ("next_step", "execute_step"),
                    ("finish_plan", "synthesize"),
                ],
            )?
            .add_finish_edge("synthesize")?;

        g.compile()
    }
}

// ============================================================================
// TEMPLATE 3: Reflexion (Actor -> Evaluator Critic -> Episodic Reflection Loop)
// ============================================================================

/// Strongly-typed state for the built-in Reflexion self-critique & episodic memory loop.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct ReflexionWorkflowState {
    pub task: String,
    pub attempt: u32,
    pub max_attempts: u32,
    pub pass_threshold: f64,
    pub current_draft: String,
    pub latest_score: f64,
    pub critiques: Vec<QualityCritique>,
    pub episodic_reflections: Vec<String>,
    pub accepted_output: Option<String>,
}

impl ReflexionWorkflowState {
    pub fn new(task: impl Into<String>, max_attempts: u32, pass_threshold: f64) -> Self {
        Self {
            task: task.into(),
            max_attempts: max_attempts.max(1),
            pass_threshold,
            ..Self::default()
        }
    }
}

/// Compiler for the built-in Reflexion (`actor -> evaluator -> reflect -> actor -> accept`) template.
pub struct ReflexionWorkflowTemplate;

impl ReflexionWorkflowTemplate {
    pub fn build(
        model: Arc<dyn TemplateModelBackend>,
    ) -> WorkflowResult<CompiledGraph<ReflexionWorkflowState>> {
        let mut g = StateGraph::<ReflexionWorkflowState>::new("template_reflexion_agent")?;
        g.add_append_list_channel("critiques", ListDedupPolicy::None, None)?;
        g.add_append_list_channel("episodic_reflections", ListDedupPolicy::ExactValue, Some(16))?;

        let m_actor = Arc::clone(&model);
        g.add_raw_node("actor_draft", NodeMetadata::new().with_tag("actor"), move |req| {
            let m = Arc::clone(&m_actor);
            async move {
                let before: ReflexionWorkflowState = req.project_state()?;
                let next_attempt = before.attempt + 1;
                let latest_ref = before
                    .episodic_reflections
                    .last()
                    .cloned()
                    .unwrap_or_default();
                let (resp, toks) = m
                    .generate_structured(
                        "reflexion_actor",
                        &before.task,
                        &json!({
                            "attempt": next_attempt,
                            "latest_reflection": latest_ref,
                        }),
                    )
                    .await?;
                let draft = resp["draft"].as_str().unwrap_or("").to_owned();
                let patch = crate::workflow_graph::types::StatePatch::new()
                    .set("attempt", next_attempt)?
                    .set("current_draft", draft)?;
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
            }
        })?;

        let m_eval = Arc::clone(&model);
        g.add_raw_node("evaluate_draft", NodeMetadata::new().with_tag("critic"), move |req| {
            let m = Arc::clone(&m_eval);
            async move {
                let before: ReflexionWorkflowState = req.project_state()?;
                let (resp, toks) = m
                    .generate_structured(
                        "reflexion_evaluator",
                        &before.current_draft,
                        &json!({ "attempt": before.attempt, "task": before.task }),
                    )
                    .await?;

                let score = resp["score"].as_f64().unwrap_or(0.0);
                let defects: Vec<String> = serde_json::from_value(
                    resp.get("defects").cloned().unwrap_or_else(|| json!([])),
                )
                .unwrap_or_default();
                let advice = resp["advice"].as_str().unwrap_or("").to_owned();
                let passed = score >= before.pass_threshold;

                let critique = QualityCritique {
                    attempt: before.attempt,
                    score,
                    passed,
                    defects,
                    improvement_advice: advice,
                };
                let patch = crate::workflow_graph::types::StatePatch::new()
                    .set("latest_score", score)?
                    .set("critiques", vec![critique])?;
                Ok(NodeExecutionOutput::from_patch(patch).with_tokens(toks))
            }
        })?;

        g.add_raw_node(
            "synthesize_reflection",
            NodeMetadata::new().with_tag("memory"),
            |req| async move {
                let st: ReflexionWorkflowState = req.project_state()?;
                let note = match st.critiques.last() {
                    Some(c) => format!(
                        "Attempt {} scored {:.2}; fix defects {:?} via: {}",
                        c.attempt, c.score, c.defects, c.improvement_advice
                    ),
                    None => format!("Attempt {} needs deeper verification", st.attempt),
                };
                let patch = crate::workflow_graph::types::StatePatch::new()
                    .set("episodic_reflections", vec![note])?;
                Ok(NodeExecutionOutput::from_patch(patch))
            },
        )?;

        g.add_node("commit_accepted", |mut st, _req| async move {
            st.accepted_output = Some(st.current_draft.clone());
            Ok(st)
        })?;

        g.add_entry_edge("actor_draft")?
            .add_edge("actor_draft", "evaluate_draft")?
            .add_conditional_edges(
                "evaluate_draft",
                |st: &ReflexionWorkflowState| {
                    if st.latest_score >= st.pass_threshold || st.attempt >= st.max_attempts.max(1)
                    {
                        Ok("accept")
                    } else {
                        Ok("reflect")
                    }
                },
                [
                    ("reflect", "synthesize_reflection"),
                    ("accept", "commit_accepted"),
                ],
            )?
            .add_edge("synthesize_reflection", "actor_draft")?
            .add_finish_edge("commit_accepted")?;

        g.compile()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workflow_graph::templates_common::{
        HeuristicTemplateBackend, InMemoryTemplateTools,
    };
    use crate::workflow_graph::types::RunStatus;

    #[tokio::test]
    async fn react_plan_execute_and_reflexion_templates_converge_end_to_end() {
        let backend = Arc::new(HeuristicTemplateBackend::new());
        let mut tools = InMemoryTemplateTools::new();
        tools.register("lookup_fact", |args| async move {
            Ok(json!({ "verified": true, "topic": args["query"] }))
        });
        let tools_arc = Arc::new(tools);

        // 1. ReAct
        let react_graph = ReActWorkflowTemplate::build(backend.clone(), tools_arc).unwrap();
        let r1 = react_graph
            .run(ReActWorkflowState::new("Pregel barrier invariants", 5))
            .await
            .unwrap();
        assert_eq!(r1.status, RunStatus::Completed);
        assert!(r1.final_state.final_answer.is_some());
        assert_eq!(r1.final_state.trajectory.len(), 2);

        // 2. Plan-and-Execute
        let plan_graph = PlanAndExecuteWorkflowTemplate::build(backend.clone()).unwrap();
        let r2 = plan_graph
            .run(PlanAndExecuteState::new("Migrate checkpoint schema"))
            .await
            .unwrap();
        assert_eq!(r2.status, RunStatus::Completed);
        assert_eq!(r2.final_state.plan.len(), 2);
        assert_eq!(r2.final_state.step_artifacts.len(), 2);
        assert!(r2.final_state.final_deliverable.is_some());

        // 3. Reflexion
        let reflexion_graph = ReflexionWorkflowTemplate::build(backend).unwrap();
        let r3 = reflexion_graph
            .run(ReflexionWorkflowState::new("Prove hash-chain tamper resistance", 4, 0.85))
            .await
            .unwrap();
        assert_eq!(r3.status, RunStatus::Completed);
        assert_eq!(r3.final_state.attempt, 2);
        assert!(r3.final_state.latest_score >= 0.85);
        assert_eq!(r3.final_state.episodic_reflections.len(), 1);
    }
}
