//! AutoGen / CrewAI Inspired Hierarchical `SupervisorOrchestrator` with DAG Topological Wave
//! Planning, Skill-Affinity Worker Matching, Concurrent Wave Dispatch, and Critique Retries.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tokio::task::JoinSet;

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::message::{Artifact, Message};
use crate::a2a_swarm::topology::handoff::ContextVariables;
use crate::a2a_swarm::topology::{
    AgentId, AgentRoster, ExecutionStepTrace, SwarmAgent, SwarmTurnInput, SwarmTurnOutput,
    TokenUsageDelta,
};

/// Declarative specification of a single delegated unit of work inside a [`SubTaskPlan`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubTaskSpec {
    /// Unique subtask identifier within the plan.
    pub subtask_id: String,
    /// Concise human-readable title.
    pub title: String,
    /// Detailed instruction delivered to the assigned worker agent.
    pub instruction: String,
    /// Optional explicit worker override (bypasses dynamic skill matching if specified).
    pub pinned_worker_id: Option<AgentId>,
    /// Required `AgentSkill` tags used to score and select capable workers.
    pub required_skill_tags: Vec<String>,
    /// Upstream `subtask_id` dependencies that must complete before this subtask starts.
    pub depends_on: Vec<String>,
    /// Higher priority subtasks are dispatched first within an execution wave.
    pub priority: u32,
    /// Maximum retry attempts if the worker fails or violates acceptance criteria.
    pub max_retries: usize,
    /// Case-insensitive substrings that MUST appear in a valid worker output (empty = accept all non-empty).
    pub required_output_keywords: Vec<String>,
    /// Minimum worker self-reported confidence required to pass review.
    pub min_confidence: f64,
}

impl SubTaskSpec {
    /// Creates a new [`SubTaskSpec`] with sensible defaults (`priority = 10`, `max_retries = 1`).
    pub fn new(
        subtask_id: impl Into<String>,
        title: impl Into<String>,
        instruction: impl Into<String>,
    ) -> Self {
        Self {
            subtask_id: subtask_id.into(),
            title: title.into(),
            instruction: instruction.into(),
            pinned_worker_id: None,
            required_skill_tags: Vec::new(),
            depends_on: Vec::new(),
            priority: 10,
            max_retries: 1,
            required_output_keywords: Vec::new(),
            min_confidence: 0.0,
        }
    }

    /// Specifies required skill tags for capability-based worker selection.
    pub fn with_skill_tags<I, S>(mut self, tags: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.required_skill_tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// Declares upstream subtask IDs that must finish before this subtask starts.
    pub fn with_dependencies<I, S>(mut self, deps: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.depends_on = deps.into_iter().map(Into::into).collect();
        self
    }

    /// Pins execution to a specific worker ID.
    pub fn pinned_to(mut self, worker_id: impl Into<String>) -> Self {
        self.pinned_worker_id = Some(worker_id.into());
        self
    }

    /// Sets quality-gate keywords and retry limit for supervisor output review.
    pub fn with_quality_gate<I, S>(
        mut self,
        keywords: I,
        min_confidence: f64,
        max_retries: usize,
    ) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.required_output_keywords = keywords.into_iter().map(Into::into).collect();
        self.min_confidence = min_confidence.clamp(0.0, 1.0);
        self.max_retries = max_retries;
        self
    }
}

/// Directed Acyclic Graph (DAG) of delegated [`SubTaskSpec`]s validated by Kahn's topological sort.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SubTaskPlan {
    goal: String,
    tasks: BTreeMap<String, SubTaskSpec>,
}

impl SubTaskPlan {
    /// Creates a new plan for `goal`.
    pub fn new(goal: impl Into<String>) -> Self {
        Self {
            goal: goal.into(),
            tasks: BTreeMap::new(),
        }
    }

    /// Overarching goal statement.
    pub fn goal(&self) -> &str {
        &self.goal
    }

    /// Adds a [`SubTaskSpec`] to the plan, rejecting duplicate IDs.
    pub fn add_subtask(&mut self, spec: SubTaskSpec) -> A2aResult<&mut Self> {
        let id = spec.subtask_id.trim().to_owned();
        if id.is_empty() {
            return Err(A2aError::Orchestration(
                "subtask_id must not be empty".to_owned(),
            ));
        }
        if self.tasks.contains_key(&id) {
            return Err(A2aError::Orchestration(format!(
                "duplicate subtask_id `{id}` in supervisor plan"
            )));
        }
        self.tasks.insert(id, spec);
        Ok(self)
    }

    /// Looks up a [`SubTaskSpec`] by ID.
    pub fn get(&self, subtask_id: &str) -> Option<&SubTaskSpec> {
        self.tasks.get(subtask_id)
    }

    /// Validates dependency references and partitions all subtasks into parallel execution waves
    /// (`Vec<Vec<String>>`), where every subtask in wave `k` depends only on waves `< k`.
    pub fn compute_execution_waves(&self) -> A2aResult<Vec<Vec<String>>> {
        if self.tasks.is_empty() {
            return Err(A2aError::Orchestration(
                "supervisor SubTaskPlan contains zero subtasks".to_owned(),
            ));
        }

        let mut in_degree: BTreeMap<String, usize> = BTreeMap::new();
        let mut dependents: BTreeMap<String, Vec<String>> = BTreeMap::new();

        for (id, spec) in &self.tasks {
            in_degree.entry(id.clone()).or_insert(0);
            let mut unique_deps = BTreeSet::new();
            for dep in &spec.depends_on {
                if dep == id {
                    return Err(A2aError::Orchestration(format!(
                        "subtask `{id}` cannot depend on itself"
                    )));
                }
                if !self.tasks.contains_key(dep) {
                    return Err(A2aError::Orchestration(format!(
                        "subtask `{id}` depends on unknown subtask `{dep}`"
                    )));
                }
                if unique_deps.insert(dep.clone()) {
                    *in_degree.entry(id.clone()).or_insert(0) += 1;
                    dependents.entry(dep.clone()).or_default().push(id.clone());
                }
            }
        }

        let mut ready: VecDeque<String> = in_degree
            .iter()
            .filter_map(|(id, &deg)| (deg == 0).then(|| id.clone()))
            .collect();

        let mut waves = Vec::new();
        let mut scheduled_count = 0_usize;

        while !ready.is_empty() {
            let mut current_wave: Vec<String> = ready.drain(..).collect();
            current_wave.sort_by(|a, b| {
                let pa = self.tasks.get(a).map_or(0, |s| s.priority);
                let pb = self.tasks.get(b).map_or(0, |s| s.priority);
                pb.cmp(&pa).then_with(|| a.cmp(b))
            });

            let mut next_ready = Vec::new();
            for id in &current_wave {
                scheduled_count += 1;
                if let Some(children) = dependents.get(id) {
                    for child in children {
                        if let Some(deg) = in_degree.get_mut(child) {
                            *deg -= 1;
                            if *deg == 0 {
                                next_ready.push(child.clone());
                            }
                        }
                    }
                }
            }

            for n in next_ready {
                ready.push_back(n);
            }
            waves.push(current_wave);
        }

        if scheduled_count != self.tasks.len() {
            let cyclic: Vec<String> = in_degree
                .into_iter()
                .filter_map(|(id, deg)| (deg > 0).then_some(id))
                .collect();
            return Err(A2aError::Orchestration(format!(
                "dependency cycle detected in SubTaskPlan involving: {}",
                cyclic.join(", ")
            )));
        }

        Ok(waves)
    }
}

/// Completed outcome for an individual delegated subtask.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubTaskExecutionRecord {
    /// Subtask identifier.
    pub subtask_id: String,
    /// Zero-based wave index in which this subtask executed.
    pub wave_index: usize,
    /// Worker agent ID that completed the subtask.
    pub assigned_worker_id: AgentId,
    /// Number of attempts executed (`1` = succeeded on first try).
    pub attempts: usize,
    /// Final accepted text output.
    pub output_text: String,
    /// Deliverable artifacts emitted by the worker.
    pub artifacts: Vec<Artifact>,
    /// Final worker confidence score.
    pub confidence: f64,
    /// Aggregated token/latency usage across all attempts for this subtask.
    pub usage: TokenUsageDelta,
}

/// Configuration for [`SupervisorOrchestrator`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorConfig {
    /// Maximum number of subtasks allowed to run concurrently inside a single wave.
    pub max_parallel_workers: usize,
    /// Whether an optional supervisor [`SwarmAgent`] synthesizes all subtask outputs at the end.
    pub run_final_synthesis: bool,
}

impl Default for SupervisorConfig {
    fn default() -> Self {
        Self {
            max_parallel_workers: 8,
            run_final_synthesis: true,
        }
    }
}

/// Comprehensive execution report returned by [`SupervisorOrchestrator::execute_plan`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SupervisorRunReport {
    /// Overarching plan goal.
    pub goal: String,
    /// Computed parallel execution waves (`wave_index -> [subtask_id]`).
    pub execution_waves: Vec<Vec<String>>,
    /// Per-subtask execution records keyed by `subtask_id`.
    pub subtask_results: BTreeMap<String, SubTaskExecutionRecord>,
    /// Final synthesized answer (from supervisor agent if configured, or structured rollup).
    pub synthesized_output: Message,
    /// Merged context variables across all completed subtasks.
    pub final_context: ContextVariables,
    /// Step-by-step trace records.
    pub traces: Vec<ExecutionStepTrace>,
    /// Total token, latency, and cost usage across workers and supervisor synthesis.
    pub total_usage: TokenUsageDelta,
}

/// Hierarchical Supervisor-Worker orchestrator dispatching DAG waves across capable workers.
pub struct SupervisorOrchestrator {
    supervisor_agent: Option<Arc<dyn SwarmAgent>>,
    workers: AgentRoster,
    config: SupervisorConfig,
}

impl SupervisorOrchestrator {
    /// Creates a new [`SupervisorOrchestrator`] over a worker [`AgentRoster`] and optional
    /// lead synthesizer `supervisor_agent`.
    pub fn new(
        supervisor_agent: Option<Arc<dyn SwarmAgent>>,
        workers: AgentRoster,
        config: SupervisorConfig,
    ) -> Self {
        Self {
            supervisor_agent,
            workers,
            config,
        }
    }

    /// Selects the highest-affinity worker for `spec`, balancing tag coverage and current wave load.
    pub fn select_worker(
        &self,
        spec: &SubTaskSpec,
        worker_loads: &HashMap<AgentId, usize>,
    ) -> A2aResult<Arc<dyn SwarmAgent>> {
        if let Some(pinned) = &spec.pinned_worker_id {
            return self.workers.require(pinned);
        }
        if self.workers.is_empty() {
            return Err(A2aError::Orchestration(
                "supervisor worker roster is empty".to_owned(),
            ));
        }

        let mut best_choice: Option<(i64, Arc<dyn SwarmAgent>)> = None;
        for (id, worker) in self.workers.iter() {
            let matched_tags = if spec.required_skill_tags.is_empty() {
                1_usize
            } else {
                spec.required_skill_tags
                    .iter()
                    .filter(|req| worker.skills().iter().any(|sk| sk.matches_tag(req)))
                    .count()
            };

            if !spec.required_skill_tags.is_empty() && matched_tags == 0 {
                continue;
            }

            let load_penalty = i64::try_from(*worker_loads.get(id).unwrap_or(&0)).unwrap_or(0) * 5;
            let score = i64::try_from(matched_tags).unwrap_or(0) * 100 - load_penalty;

            if best_choice.as_ref().is_none_or(|(b_score, _)| score > *b_score) {
                best_choice = Some((score, Arc::clone(worker)));
            }
        }

        best_choice.map(|(_, w)| w).ok_or_else(|| {
            A2aError::Orchestration(format!(
                "no registered worker matches required skill tags {:?} for subtask `{}`",
                spec.required_skill_tags, spec.subtask_id
            ))
        })
    }

    /// Validates `plan`, schedules parallel topological waves, runs worker critique/retry loops,
    /// and produces the synthesized [`SupervisorRunReport`].
    pub async fn execute_plan(
        &self,
        plan: &SubTaskPlan,
        mut context: ContextVariables,
    ) -> A2aResult<SupervisorRunReport> {
        let waves = plan.compute_execution_waves()?;
        let mut subtask_results: BTreeMap<String, SubTaskExecutionRecord> = BTreeMap::new();
        let mut traces = Vec::new();
        let mut total_usage = TokenUsageDelta::default();
        let max_conc = self.config.max_parallel_workers.max(1);

        for (wave_idx, wave_ids) in waves.iter().enumerate() {
            let mut worker_loads: HashMap<AgentId, usize> = HashMap::new();

            for chunk in wave_ids.chunks(max_conc) {
                let mut join_set = JoinSet::new();

                for sub_id in chunk {
                    let spec = plan
                        .get(sub_id)
                        .expect("wave ID came from validated plan")
                        .clone();
                    let worker = self.select_worker(&spec, &worker_loads)?;
                    *worker_loads.entry(worker.id().to_owned()).or_insert(0) += 1;

                    let mut upstream_outputs = BTreeMap::new();
                    for dep_id in &spec.depends_on {
                        if let Some(done) = subtask_results.get(dep_id) {
                            upstream_outputs.insert(dep_id.clone(), done.output_text.clone());
                        }
                    }
                    let ctx_snapshot = context.clone();

                    join_set.spawn(async move {
                        run_subtask_with_critique_retries(
                            wave_idx,
                            spec,
                            worker,
                            ctx_snapshot,
                            upstream_outputs,
                        )
                        .await
                    });
                }

                while let Some(joined) = join_set.join_next().await {
                    let (record, last_output) = joined.map_err(|err| {
                        A2aError::Orchestration(format!("worker task panicked or aborted: {err}"))
                    })??;
                    total_usage.accumulate(record.usage);
                    context.merge_from(&last_output.context_updates);
                    traces.push(ExecutionStepTrace::from_output(
                        traces.len(),
                        "supervisor",
                        &last_output,
                    ));
                    subtask_results.insert(record.subtask_id.clone(), record);
                }
            }
        }

        let synthesized_output = if self.config.run_final_synthesis
            && let Some(sup) = &self.supervisor_agent
        {
            let upstream_map: BTreeMap<String, String> = subtask_results
                .iter()
                .map(|(k, v)| (k.clone(), v.output_text.clone()))
                .collect();
            let prompt = format_synthesis_prompt(plan.goal(), &subtask_results);
            let sup_input = SwarmTurnInput {
                turn_index: traces.len(),
                instruction: Message::user_text(prompt),
                visible_history: Vec::new(),
                context: context.clone(),
                upstream_outputs: upstream_map,
            };
            let sup_out = sup.execute_turn(sup_input).await?;
            total_usage.accumulate(sup_out.usage);
            context.merge_from(&sup_out.context_updates);
            traces.push(ExecutionStepTrace::from_output(
                traces.len(),
                "supervisor-synthesis",
                &sup_out,
            ));
            sup_out.message
        } else {
            Message::agent_text(format_synthesis_prompt(plan.goal(), &subtask_results))
        };

        Ok(SupervisorRunReport {
            goal: plan.goal().to_owned(),
            execution_waves: waves,
            subtask_results,
            synthesized_output,
            final_context: context,
            traces,
            total_usage,
        })
    }
}

async fn run_subtask_with_critique_retries(
    wave_index: usize,
    spec: SubTaskSpec,
    worker: Arc<dyn SwarmAgent>,
    mut context: ContextVariables,
    upstream_outputs: BTreeMap<String, String>,
) -> A2aResult<(SubTaskExecutionRecord, SwarmTurnOutput)> {
    let max_attempts = spec.max_retries.saturating_add(1);
    let mut cumulative_usage = TokenUsageDelta::default();
    let mut critique_feedback: Option<String> = None;

    for attempt in 1..=max_attempts {
        let mut prompt = format!("### Subtask `{}`: {}\n{}", spec.subtask_id, spec.title, spec.instruction);
        if !upstream_outputs.is_empty() {
            prompt.push_str("\n\n### Upstream Inputs:\n");
            for (dep, val) in &upstream_outputs {
                prompt.push_str(&format!("- `{dep}`: {val}\n"));
            }
        }
        if let Some(feedback) = &critique_feedback {
            prompt.push_str(&format!(
                "\n\n### Supervisor Critique (Retry {attempt}/{max_attempts}):\n{feedback}"
            ));
        }

        let input = SwarmTurnInput {
            turn_index: attempt - 1,
            instruction: Message::user_text(prompt),
            visible_history: Vec::new(),
            context: context.clone(),
            upstream_outputs: upstream_outputs.clone(),
        };

        match worker.execute_turn(input).await {
            Ok(out) => {
                cumulative_usage.accumulate(out.usage);
                context.merge_from(&out.context_updates);
                let text = out.message.combined_text();
                match validate_subtask_output(&spec, &text, out.confidence) {
                    Ok(()) => {
                        let rec = SubTaskExecutionRecord {
                            subtask_id: spec.subtask_id,
                            wave_index,
                            assigned_worker_id: worker.id().to_owned(),
                            attempts: attempt,
                            output_text: text,
                            artifacts: out.artifacts.clone(),
                            confidence: out.confidence,
                            usage: cumulative_usage,
                        };
                        return Ok((rec, out));
                    }
                    Err(reason) if attempt < max_attempts => {
                        critique_feedback = Some(reason);
                    }
                    Err(reason) => {
                        return Err(A2aError::Orchestration(format!(
                            "subtask `{}` failed supervisor quality gate after {attempt} attempts: {reason}",
                            spec.subtask_id
                        )));
                    }
                }
            }
            Err(err) if attempt < max_attempts => {
                critique_feedback = Some(format!("previous attempt errored: {err}"));
            }
            Err(err) => return Err(err),
        }
    }

    Err(A2aError::Orchestration(format!(
        "subtask `{}` exhausted retry budget",
        spec.subtask_id
    )))
}

fn validate_subtask_output(spec: &SubTaskSpec, text: &str, confidence: f64) -> Result<(), String> {
    if text.trim().is_empty() {
        return Err("worker emitted empty text response".to_owned());
    }
    if confidence < spec.min_confidence {
        return Err(format!(
            "worker confidence {confidence:.2} below required {:.2}",
            spec.min_confidence
        ));
    }
    let lower = text.to_ascii_lowercase();
    for kw in &spec.required_output_keywords {
        if !lower.contains(&kw.to_ascii_lowercase()) {
            return Err(format!("output missing required keyword `{kw}`"));
        }
    }
    Ok(())
}

fn format_synthesis_prompt(
    goal: &str,
    results: &BTreeMap<String, SubTaskExecutionRecord>,
) -> String {
    let mut out = format!("Goal: {goal}\nCompleted Subtasks:\n");
    for (id, rec) in results {
        out.push_str(&format!(
            "- [{}] (worker={}, wave={}, attempts={}): {}\n",
            id, rec.assigned_worker_id, rec.wave_index, rec.attempts, rec.output_text
        ));
    }
    out
}
