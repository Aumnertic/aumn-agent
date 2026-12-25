//! CrewAI-Inspired Declarative `CrewPipeline` with `{{var}}` Template Interpolation,
//! Sequential Stages, Parallel Fan-Out Map-Reduce Stages, and Conditional Branching Gates.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::message::{Artifact, Message};
use crate::a2a_swarm::topology::handoff::{ContextVariables, HandoffGuard};
use crate::a2a_swarm::topology::{
    AgentId, AgentRoster, ExecutionStepTrace, SwarmTurnInput, TokenUsageDelta,
};

/// Single stage topology pattern inside a [`CrewPipeline`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum PipelineStageKind {
    /// Single agent executes `prompt_template` and binds its text output under `stage_id`.
    Sequential {
        /// Assigned agent ID.
        agent_id: AgentId,
        /// Prompt template supporting `{{goal}}`, `{{stage.<id>}}`, and `{{ctx.<key>}}`.
        prompt_template: String,
        /// Optional JSON object keys required when the stage requests structured JSON output.
        required_json_keys: Vec<String>,
    },
    /// Dispatches parallel agents concurrently and joins their outputs using `join_separator`.
    FanOutMapReduce {
        /// List of `(branch_label, agent_id, prompt_template)` branches run concurrently.
        branches: Vec<(String, AgentId, String)>,
        /// Optional synthesizer agent combining all branch outputs; if `None`, concatenates them.
        reducer_agent_id: Option<AgentId>,
        /// Separator used when concatenating branch results.
        join_separator: String,
    },
    /// Evaluates ordered `(HandoffGuard, agent_id, prompt_template)` arms against current
    /// [`ContextVariables`] and runs the first matching arm.
    ConditionalBranch {
        /// Ordered guard arms.
        arms: Vec<(HandoffGuard, AgentId, String)>,
        /// Optional fallback `(agent_id, prompt_template)` when no guard matches.
        fallback: Option<(AgentId, String)>,
    },
}

/// Named stage definition inside a [`CrewPipeline`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineStage {
    /// Unique stage identifier used as `{{stage.<stage_id>}}` in downstream templates.
    pub stage_id: String,
    /// Stage execution mechanics.
    pub kind: PipelineStageKind,
}

impl PipelineStage {
    /// Creates a sequential single-agent stage.
    pub fn sequential(
        stage_id: impl Into<String>,
        agent_id: impl Into<String>,
        prompt_template: impl Into<String>,
    ) -> Self {
        Self {
            stage_id: stage_id.into(),
            kind: PipelineStageKind::Sequential {
                agent_id: agent_id.into(),
                prompt_template: prompt_template.into(),
                required_json_keys: Vec::new(),
            },
        }
    }

    /// Creates a sequential stage requiring the output to parse as JSON containing `required_keys`.
    pub fn sequential_json<I, S>(
        stage_id: impl Into<String>,
        agent_id: impl Into<String>,
        prompt_template: impl Into<String>,
        required_keys: I,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        Self {
            stage_id: stage_id.into(),
            kind: PipelineStageKind::Sequential {
                agent_id: agent_id.into(),
                prompt_template: prompt_template.into(),
                required_json_keys: required_keys.into_iter().map(Into::into).collect(),
            },
        }
    }

    /// Creates a parallel fan-out / map-reduce stage.
    pub fn fan_out(
        stage_id: impl Into<String>,
        branches: Vec<(String, AgentId, String)>,
        reducer_agent_id: Option<AgentId>,
    ) -> Self {
        Self {
            stage_id: stage_id.into(),
            kind: PipelineStageKind::FanOutMapReduce {
                branches,
                reducer_agent_id,
                join_separator: "\n---\n".to_owned(),
            },
        }
    }

    /// Creates a conditional routing stage evaluated against [`ContextVariables`].
    pub fn conditional(
        stage_id: impl Into<String>,
        arms: Vec<(HandoffGuard, AgentId, String)>,
        fallback: Option<(AgentId, String)>,
    ) -> Self {
        Self {
            stage_id: stage_id.into(),
            kind: PipelineStageKind::ConditionalBranch { arms, fallback },
        }
    }
}

/// Result report returned by [`CrewPipeline::execute`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PipelineRunReport {
    /// Outputs produced by each completed stage keyed by `stage_id`.
    pub stage_outputs: BTreeMap<String, String>,
    /// Final output message of the terminal stage.
    pub final_output: Message,
    /// Artifacts collected across all stages.
    pub artifacts: Vec<Artifact>,
    /// Final merged context variables.
    pub context: ContextVariables,
    /// Ordered step execution traces.
    pub traces: Vec<ExecutionStepTrace>,
    /// Total token, latency, and cost usage.
    pub total_usage: TokenUsageDelta,
}

/// CrewAI-style multi-stage pipeline executor over an [`AgentRoster`].
#[derive(Clone)]
pub struct CrewPipeline {
    roster: AgentRoster,
    stages: Vec<PipelineStage>,
}

impl CrewPipeline {
    /// Creates an empty [`CrewPipeline`] bound to `roster`.
    pub fn new(roster: AgentRoster) -> Self {
        Self {
            roster,
            stages: Vec::new(),
        }
    }

    /// Appends a [`PipelineStage`], rejecting duplicate stage IDs.
    pub fn add_stage(&mut self, stage: PipelineStage) -> A2aResult<&mut Self> {
        if stage.stage_id.trim().is_empty() {
            return Err(A2aError::Orchestration(
                "pipeline stage_id must not be empty".to_owned(),
            ));
        }
        if self.stages.iter().any(|s| s.stage_id == stage.stage_id) {
            return Err(A2aError::Orchestration(format!(
                "duplicate pipeline stage_id `{}`",
                stage.stage_id
            )));
        }
        self.stages.push(stage);
        Ok(self)
    }

    /// Executes all stages in order, interpolating `{{goal}}`, `{{stage.<id>}}`, and `{{ctx.<key>}}`.
    pub async fn execute(
        &self,
        goal: &str,
        mut context: ContextVariables,
    ) -> A2aResult<PipelineRunReport> {
        if self.stages.is_empty() {
            return Err(A2aError::Orchestration(
                "cannot execute empty CrewPipeline".to_owned(),
            ));
        }

        let mut stage_outputs: BTreeMap<String, String> = BTreeMap::new();
        let mut artifacts = Vec::new();
        let mut traces = Vec::new();
        let mut total_usage = TokenUsageDelta::default();
        let mut last_message = Message::agent_text("");

        for stage in &self.stages {
            match &stage.kind {
                PipelineStageKind::Sequential {
                    agent_id,
                    prompt_template,
                    required_json_keys,
                } => {
                    let agent = self.roster.require(agent_id)?;
                    let rendered =
                        interpolate_template(prompt_template, goal, &stage_outputs, &context);
                    let out = agent
                        .execute_turn(SwarmTurnInput {
                            turn_index: traces.len(),
                            instruction: Message::user_text(rendered),
                            visible_history: Vec::new(),
                            context: context.clone(),
                            upstream_outputs: stage_outputs.clone(),
                        })
                        .await?;

                    let text = out.message.combined_text();
                    if !required_json_keys.is_empty() {
                        validate_json_keys(&stage.stage_id, &text, required_json_keys)?;
                    }
                    total_usage.accumulate(out.usage);
                    context.merge_from(&out.context_updates);
                    artifacts.extend(out.artifacts.clone());
                    traces.push(ExecutionStepTrace::from_output(
                        traces.len(),
                        "pipeline-sequential",
                        &out,
                    ));
                    stage_outputs.insert(stage.stage_id.clone(), text);
                    last_message = out.message;
                }
                PipelineStageKind::FanOutMapReduce {
                    branches,
                    reducer_agent_id,
                    join_separator,
                } => {
                    if branches.is_empty() {
                        return Err(A2aError::Orchestration(format!(
                            "fan-out stage `{}` has zero branches",
                            stage.stage_id
                        )));
                    }
                    let mut join_set = JoinSet::new();
                    for (idx, (label, agent_id, tmpl)) in branches.iter().enumerate() {
                        let agent = self.roster.require(agent_id)?;
                        let rendered = interpolate_template(tmpl, goal, &stage_outputs, &context);
                        let ctx_clone = context.clone();
                        let up_clone = stage_outputs.clone();
                        let branch_label = label.clone();
                        join_set.spawn(async move {
                            let res = agent
                                .execute_turn(SwarmTurnInput {
                                    turn_index: idx,
                                    instruction: Message::user_text(rendered),
                                    visible_history: Vec::new(),
                                    context: ctx_clone,
                                    upstream_outputs: up_clone,
                                })
                                .await?;
                            Ok::<_, A2aError>((idx, branch_label, res))
                        });
                    }

                    let mut branch_results = Vec::with_capacity(branches.len());
                    while let Some(joined) = join_set.join_next().await {
                        let item = joined.map_err(|err| {
                            A2aError::Orchestration(format!("fan-out branch aborted: {err}"))
                        })??;
                        branch_results.push(item);
                    }
                    branch_results.sort_by_key(|(idx, _, _)| *idx);

                    let mut combined_parts = Vec::with_capacity(branch_results.len());
                    for (_, label, out) in branch_results {
                        total_usage.accumulate(out.usage);
                        context.merge_from(&out.context_updates);
                        artifacts.extend(out.artifacts.clone());
                        traces.push(ExecutionStepTrace::from_output(
                            traces.len(),
                            "pipeline-fanout",
                            &out,
                        ));
                        combined_parts.push(format!("[{label}]: {}", out.message.combined_text()));
                    }
                    let joined_text = combined_parts.join(join_separator);

                    if let Some(reducer_id) = reducer_agent_id {
                        let reducer = self.roster.require(reducer_id)?;
                        let red_out = reducer
                            .execute_turn(SwarmTurnInput {
                                turn_index: traces.len(),
                                instruction: Message::user_text(format!(
                                    "Synthesize parallel branch outputs for `{goal}`:\n{joined_text}"
                                )),
                                visible_history: Vec::new(),
                                context: context.clone(),
                                upstream_outputs: stage_outputs.clone(),
                            })
                            .await?;
                        total_usage.accumulate(red_out.usage);
                        context.merge_from(&red_out.context_updates);
                        artifacts.extend(red_out.artifacts.clone());
                        traces.push(ExecutionStepTrace::from_output(
                            traces.len(),
                            "pipeline-reduce",
                            &red_out,
                        ));
                        stage_outputs
                            .insert(stage.stage_id.clone(), red_out.message.combined_text());
                        last_message = red_out.message;
                    } else {
                        stage_outputs.insert(stage.stage_id.clone(), joined_text.clone());
                        last_message = Message::agent_text(joined_text);
                    }
                }
                PipelineStageKind::ConditionalBranch { arms, fallback } => {
                    let mut chosen: Option<(&str, &str)> = None;
                    for (guard, agent_id, tmpl) in arms {
                        if guard.evaluate(&context).is_ok() {
                            chosen = Some((agent_id.as_str(), tmpl.as_str()));
                            break;
                        }
                    }
                    if chosen.is_none()
                        && let Some((fb_agent, fb_tmpl)) = fallback
                    {
                        chosen = Some((fb_agent.as_str(), fb_tmpl.as_str()));
                    }
                    let (agent_id, tmpl) = chosen.ok_or_else(|| {
                        A2aError::Orchestration(format!(
                            "no conditional arm matched and no fallback configured in stage `{}`",
                            stage.stage_id
                        ))
                    })?;

                    let agent = self.roster.require(agent_id)?;
                    let rendered = interpolate_template(tmpl, goal, &stage_outputs, &context);
                    let out = agent
                        .execute_turn(SwarmTurnInput {
                            turn_index: traces.len(),
                            instruction: Message::user_text(rendered),
                            visible_history: Vec::new(),
                            context: context.clone(),
                            upstream_outputs: stage_outputs.clone(),
                        })
                        .await?;
                    total_usage.accumulate(out.usage);
                    context.merge_from(&out.context_updates);
                    artifacts.extend(out.artifacts.clone());
                    traces.push(ExecutionStepTrace::from_output(
                        traces.len(),
                        "pipeline-conditional",
                        &out,
                    ));
                    stage_outputs.insert(stage.stage_id.clone(), out.message.combined_text());
                    last_message = out.message;
                }
            }
        }

        Ok(PipelineRunReport {
            stage_outputs,
            final_output: last_message,
            artifacts,
            context,
            traces,
            total_usage,
        })
    }
}

/// Interpolates `{{goal}}`, `{{stage.<id>}}`, and `{{ctx.<key>}}` placeholders.
pub fn interpolate_template(
    template: &str,
    goal: &str,
    stage_outputs: &BTreeMap<String, String>,
    context: &ContextVariables,
) -> String {
    let mut rendered = template.replace("{{goal}}", goal);
    for (stage_id, val) in stage_outputs {
        let token = format!("{{{{stage.{stage_id}}}}}");
        rendered = rendered.replace(&token, val);
    }
    for (key, val) in context.iter() {
        let token = format!("{{{{ctx.{key}}}}}");
        rendered = rendered.replace(&token, &val.render_inline());
    }
    rendered
}

fn validate_json_keys(stage_id: &str, raw_text: &str, required_keys: &[String]) -> A2aResult<()> {
    let parsed: serde_json::Value = serde_json::from_str(raw_text.trim()).map_err(|err| {
        A2aError::Orchestration(format!(
            "pipeline stage `{stage_id}` expected valid JSON object output: {err}"
        ))
    })?;
    let obj = parsed.as_object().ok_or_else(|| {
        A2aError::Orchestration(format!(
            "pipeline stage `{stage_id}` output JSON is not an object"
        ))
    })?;
    for key in required_keys {
        if !obj.contains_key(key) {
            return Err(A2aError::Orchestration(format!(
                "pipeline stage `{stage_id}` JSON output missing required key `{key}`"
            )));
        }
    }
    Ok(())
}
