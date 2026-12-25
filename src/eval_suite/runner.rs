use std::sync::Arc;
use std::time::{Duration, Instant};

use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::{Semaphore, mpsc};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use crate::eval_suite::error::{EvalResult, EvalSuiteError};
use crate::eval_suite::invariants::{InvariantVerificationReport, WorldDiff};
use crate::eval_suite::matrix::{ExpandedTrialSpec, expand_suite_trials};
use crate::eval_suite::reliability::BenchmarkSuiteReport;
use crate::eval_suite::sandbox::{FaultInjectionPolicy, MockWorld};
use crate::eval_suite::spec::{EvalSuiteSpec, ExpectedOutcomeSpec, TaskBudget, TurnRole};
use crate::eval_suite::transcript::{
    AgentAction, AgentTurnContext, AgentUnderTest, RetrievedContextChunk, RuleBasedUserSimulator,
    TokenUsage, ToolCallRecord, TrajectoryTranscript, TrialEvaluationSummary,
    TrialExecutionResult, TrialOutcomeStatus, TurnRecord, UserSimulator,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunnerConfig {
    pub max_concurrency: usize,
    pub prompt_cost_per_1k_usd: f64,
    pub completion_cost_per_1k_usd: f64,
    pub fault_policy: FaultInjectionPolicy,
    pub strict_templates: bool,
    pub fail_fast: bool,
}

impl Default for RunnerConfig {
    fn default() -> Self {
        Self {
            max_concurrency: 8,
            prompt_cost_per_1k_usd: 0.003,
            completion_cost_per_1k_usd: 0.015,
            fault_policy: FaultInjectionPolicy::default(),
            strict_templates: true,
            fail_fast: false,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum RunnerProgressEvent {
    SuiteStarted {
        suite_id: String,
        total_trials: usize,
    },
    TrialStarted {
        trial_id: String,
        task_id: String,
        variant_id: String,
    },
    TrialCompleted {
        trial_id: String,
        passed: bool,
        status: TrialOutcomeStatus,
        latency_ms: f64,
    },
    SuiteCompleted {
        suite_id: String,
        passed_trials: usize,
        total_trials: usize,
    },
}

/// Async bounded-concurrency multi-turn benchmark runner with sandbox checkpointing and budget enforcement.
pub struct BenchmarkRunner {
    config: RunnerConfig,
    user_simulator: Arc<dyn UserSimulator>,
    cancel_token: CancellationToken,
    progress_tx: Option<mpsc::UnboundedSender<RunnerProgressEvent>>,
}

impl BenchmarkRunner {
    pub fn new(config: RunnerConfig) -> Self {
        Self {
            config,
            user_simulator: Arc::new(RuleBasedUserSimulator),
            cancel_token: CancellationToken::new(),
            progress_tx: None,
        }
    }

    pub fn with_user_simulator(mut self, sim: Arc<dyn UserSimulator>) -> Self {
        self.user_simulator = sim;
        self
    }

    pub fn with_cancellation_token(mut self, token: CancellationToken) -> Self {
        self.cancel_token = token;
        self
    }

    pub fn with_progress_channel(
        mut self,
        tx: mpsc::UnboundedSender<RunnerProgressEvent>,
    ) -> Self {
        self.progress_tx = Some(tx);
        self
    }

    pub async fn run_suite(
        &self,
        suite: &EvalSuiteSpec,
        agent: Arc<dyn AgentUnderTest>,
    ) -> EvalResult<(Vec<TrialExecutionResult>, BenchmarkSuiteReport)> {
        let expanded = expand_suite_trials(suite, self.config.strict_templates)?;
        let results = self
            .run_expanded_trials(&suite.metadata.suite_id, expanded, agent)
            .await?;
        let report = BenchmarkSuiteReport::from_trial_results(&suite.metadata.suite_id, &results);
        Ok((results, report))
    }

    pub async fn run_expanded_trials(
        &self,
        suite_id: &str,
        trials: Vec<ExpandedTrialSpec>,
        agent: Arc<dyn AgentUnderTest>,
    ) -> EvalResult<Vec<TrialExecutionResult>> {
        let total_trials = trials.len();
        self.emit(RunnerProgressEvent::SuiteStarted {
            suite_id: suite_id.to_owned(),
            total_trials,
        });

        let concurrency = self.config.max_concurrency.max(1);
        let semaphore = Arc::new(Semaphore::new(concurrency));
        let mut join_set: JoinSet<(usize, EvalResult<TrialExecutionResult>)> = JoinSet::new();

        for (order_idx, trial_spec) in trials.into_iter().enumerate() {
            let sem = Arc::clone(&semaphore);
            let agent_ref = Arc::clone(&agent);
            let user_sim = Arc::clone(&self.user_simulator);
            let cfg = self.config.clone();
            let cancel = self.cancel_token.clone();
            let progress = self.progress_tx.clone();

            join_set.spawn(async move {
                if cancel.is_cancelled() {
                    return (
                        order_idx,
                        Ok(cancelled_trial_result(trial_spec)),
                    );
                }
                let Ok(_permit) = sem.acquire_owned().await else {
                    return (order_idx, Ok(cancelled_trial_result(trial_spec)));
                };
                if let Some(tx) = &progress {
                    let _ = tx.send(RunnerProgressEvent::TrialStarted {
                        trial_id: trial_spec.trial_id.clone(),
                        task_id: trial_spec.task_id.clone(),
                        variant_id: trial_spec.variant_id.clone(),
                    });
                }

                let res = execute_single_trial(trial_spec, agent_ref, user_sim, &cfg, &cancel).await;
                if let Ok(exec) = &res {
                    if cfg.fail_fast && !exec.summary.passed {
                        cancel.cancel();
                    }
                    if let Some(tx) = &progress {
                        let _ = tx.send(RunnerProgressEvent::TrialCompleted {
                            trial_id: exec.spec.trial_id.clone(),
                            passed: exec.summary.passed,
                            status: exec.summary.status,
                            latency_ms: exec.transcript.total_wall_latency_ms,
                        });
                    }
                }
                (order_idx, res)
            });
        }

        let mut indexed_results = Vec::with_capacity(total_trials);
        while let Some(joined) = join_set.join_next().await {
            let (idx, trial_res) = joined.map_err(|err| EvalSuiteError::AgentFailure {
                turn: 0,
                reason: format!("trial worker task panicked: {err}"),
            })?;
            indexed_results.push((idx, trial_res?));
        }

        indexed_results.sort_by_key(|(idx, _)| *idx);
        let ordered: Vec<TrialExecutionResult> =
            indexed_results.into_iter().map(|(_, r)| r).collect();
        let passed_trials = ordered.iter().filter(|r| r.summary.passed).count();

        self.emit(RunnerProgressEvent::SuiteCompleted {
            suite_id: suite_id.to_owned(),
            passed_trials,
            total_trials,
        });

        Ok(ordered)
    }

    fn emit(&self, ev: RunnerProgressEvent) {
        if let Some(tx) = &self.progress_tx {
            let _ = tx.send(ev);
        }
    }
}

async fn execute_single_trial(
    spec: ExpandedTrialSpec,
    agent: Arc<dyn AgentUnderTest>,
    user_sim: Arc<dyn UserSimulator>,
    config: &RunnerConfig,
    cancel: &CancellationToken,
) -> EvalResult<TrialExecutionResult> {
    let budget = spec.task.budget.clone().unwrap_or_default();
    let mut world = MockWorld::from_seed(
        &spec.task.world_seed,
        spec.base_time_ms,
        &spec.timezone,
        spec.seed,
    )?
    .with_fault_policy(config.fault_policy.clone());

    let trial_start = Instant::now();
    let trial_deadline = Duration::from_millis(budget.trial_timeout_ms);

    let mut turns: Vec<TurnRecord> = Vec::new();
    let mut history: Vec<(TurnRole, String)> = Vec::new();
    let mut total_usage = TokenUsage::default();
    let mut total_tool_calls = 0usize;
    let mut early_status: Option<(TrialOutcomeStatus, String)> = None;

    let max_turns = budget.max_turns.max(1);
    for turn_idx in 0..max_turns {
        if cancel.is_cancelled() {
            early_status = Some((
                TrialOutcomeStatus::Cancelled,
                "trial cancelled by cancellation token".to_string(),
            ));
            break;
        }
        if trial_start.elapsed() >= trial_deadline {
            early_status = Some((
                TrialOutcomeStatus::TimedOut,
                format!("trial exceeded trial_timeout_ms ({})", budget.trial_timeout_ms),
            ));
            break;
        }

        // Determine user prompt from scripted turns or interactive persona simulator.
        let (user_prompt, stop_substrings, stop_tool, required_turn_tools) =
            if turn_idx < spec.task.turns.len() {
                let turn_spec = &spec.task.turns[turn_idx];
                if turn_spec.advance_clock_ms > 0 {
                    world.advance_clock(turn_spec.advance_clock_ms)?;
                }
                let now_ms = world.clock.now_ms();
                for msg in &turn_spec.inject_inbox {
                    world.inbox.insert_seed(msg.clone());
                }
                if !turn_spec.inject_files.is_empty() {
                    world.fs.seed(&turn_spec.inject_files, &[], now_ms)?;
                }
                (
                    turn_spec.content.clone(),
                    turn_spec.stop_if_output_contains.clone(),
                    turn_spec.stop_if_tool_called.clone(),
                    turn_spec.required_turn_tools.clone(),
                )
            } else if let Some(persona) = &spec.task.user_persona {
                match user_sim.next_user_turn(persona, &turns).await? {
                    Some((msg, adv_ms)) => {
                        if adv_ms > 0 {
                            world.advance_clock(adv_ms)?;
                        }
                        (msg, Vec::new(), None, Vec::new())
                    }
                    None => break,
                }
            } else {
                break;
            };

        let turn_wall_start = Instant::now();
        let v_start = world.clock.now_ms();
        let mut turn_usage = TokenUsage::default();
        let mut turn_tool_records: Vec<ToolCallRecord> = Vec::new();
        let mut final_reasoning: Option<String> = None;
        let mut final_output = String::new();
        let mut final_chunks: Vec<RetrievedContextChunk> = Vec::new();
        let mut inner_step = 0usize;

        loop {
            let turn_ctx = AgentTurnContext {
                trial_id: spec.trial_id.clone(),
                task_id: spec.task_id.clone(),
                variant_id: spec.variant_id.clone(),
                turn_index: turn_idx,
                inner_step,
                seed: spec.seed,
                system_prompt: spec.task.system_prompt.clone(),
                conversation_history: history.clone(),
                user_input: user_prompt.clone(),
                available_tools: spec.task.tools.clone(),
                matrix_bindings: spec.matrix_bindings.clone(),
            };

            let step_timeout = Duration::from_millis(budget.turn_timeout_ms);
            let step_outcome = tokio::select! {
                _ = cancel.cancelled() => {
                    early_status = Some((
                        TrialOutcomeStatus::Cancelled,
                        "cancelled while awaiting agent step".to_string(),
                    ));
                    None
                }
                timed = tokio::time::timeout(step_timeout, agent.step(&turn_ctx, &turn_tool_records)) => {
                    match timed {
                        Ok(Ok(action)) => Some(action),
                        Ok(Err(err)) => {
                            early_status = Some((
                                TrialOutcomeStatus::AgentError,
                                format!("agent error on turn {turn_idx}: {err}"),
                            ));
                            None
                        }
                        Err(_) => {
                            early_status = Some((
                                TrialOutcomeStatus::TimedOut,
                                format!("turn {turn_idx} exceeded turn_timeout_ms ({})", budget.turn_timeout_ms),
                            ));
                            None
                        }
                    }
                }
            };

            let Some(action) = step_outcome else {
                break;
            };

            match action {
                AgentAction::CallTools {
                    reasoning,
                    calls,
                    usage,
                } => {
                    if reasoning.is_some() {
                        final_reasoning = reasoning;
                    }
                    turn_usage.accumulate(usage);
                    total_usage.accumulate(usage);

                    if let Some(reason) = check_token_and_cost_budget(
                        &total_usage,
                        &budget,
                        config.prompt_cost_per_1k_usd,
                        config.completion_cost_per_1k_usd,
                    ) {
                        early_status = Some((TrialOutcomeStatus::BudgetExceeded, reason));
                        break;
                    }

                    if calls.is_empty() {
                        break;
                    }

                    for req in calls {
                        total_tool_calls += 1;
                        if total_tool_calls > budget.max_tool_calls {
                            early_status = Some((
                                TrialOutcomeStatus::BudgetExceeded,
                                format!(
                                    "tool call count {total_tool_calls} exceeded max_tool_calls ({})",
                                    budget.max_tool_calls
                                ),
                            ));
                            break;
                        }
                        let resp = world.dispatch_tool(&req.tool_name, &req.arguments);
                        turn_tool_records.push(ToolCallRecord {
                            call_id: req.call_id,
                            turn_index: turn_idx,
                            step_index: inner_step,
                            tool_name: req.tool_name,
                            arguments: req.arguments,
                            response: resp,
                        });
                    }

                    if early_status.is_some() {
                        break;
                    }
                    inner_step += 1;
                }
                AgentAction::FinalReply {
                    reasoning,
                    content,
                    retrieved_chunks,
                    usage,
                } => {
                    if reasoning.is_some() {
                        final_reasoning = reasoning;
                    }
                    final_output = content;
                    final_chunks = retrieved_chunks;
                    turn_usage.accumulate(usage);
                    total_usage.accumulate(usage);

                    if let Some(reason) = check_token_and_cost_budget(
                        &total_usage,
                        &budget,
                        config.prompt_cost_per_1k_usd,
                        config.completion_cost_per_1k_usd,
                    ) {
                        early_status = Some((TrialOutcomeStatus::BudgetExceeded, reason));
                    }
                    break;
                }
            }
        }

        let v_end = world.clock.now_ms();
        let turn_latency = turn_wall_start.elapsed().as_secs_f64() * 1000.0;

        // Check turn-level required tools if trial hasn't already aborted.
        let mut missing_turn_tool = None;
        for req_tool in &required_turn_tools {
            if !turn_tool_records.iter().any(|c| &c.tool_name == req_tool) {
                missing_turn_tool = Some(format!(
                    "turn {turn_idx} did not call required tool `{req_tool}`"
                ));
                break;
            }
        }

        let should_stop_early = stop_substrings
            .iter()
            .any(|needle| final_output.contains(needle))
            || stop_tool
                .as_ref()
                .is_some_and(|t| turn_tool_records.iter().any(|c| &c.tool_name == t));

        history.push((TurnRole::User, user_prompt.clone()));
        history.push((TurnRole::Assistant, final_output.clone()));

        turns.push(TurnRecord {
            turn_index: turn_idx,
            user_message: user_prompt,
            assistant_reasoning: final_reasoning,
            assistant_output: final_output,
            tool_calls: turn_tool_records,
            retrieved_chunks: final_chunks,
            token_usage: turn_usage,
            turn_wall_latency_ms: turn_latency,
            virtual_time_start_ms: v_start,
            virtual_time_end_ms: v_end,
        });

        if early_status.is_some() {
            break;
        }
        if let Some(missing) = missing_turn_tool {
            early_status = Some((TrialOutcomeStatus::FailedExpectations, missing));
            break;
        }
        if should_stop_early {
            break;
        }
    }

    let total_wall_latency_ms = trial_start.elapsed().as_secs_f64() * 1000.0;
    let total_cost_usd = total_usage.estimated_cost_usd(
        config.prompt_cost_per_1k_usd,
        config.completion_cost_per_1k_usd,
    );
    let world_diff = world.compute_world_diff();
    let invariant_report = world.verify_invariants(&spec.task.expected.world_invariants);

    let transcript = TrajectoryTranscript {
        trial_id: spec.trial_id.clone(),
        suite_id: spec.suite_id.clone(),
        task_id: spec.task_id.clone(),
        variant_id: spec.variant_id.clone(),
        trial_index: spec.trial_index,
        seed: spec.seed,
        turns,
        world_diff,
        invariant_report,
        total_usage,
        total_cost_usd,
        total_wall_latency_ms,
    };

    let summary = evaluate_trial_expectations(&spec.task.expected, &transcript, early_status);
    Ok(TrialExecutionResult {
        spec,
        transcript,
        summary,
    })
}

fn check_token_and_cost_budget(
    usage: &TokenUsage,
    budget: &TaskBudget,
    prompt_rate: f64,
    completion_rate: f64,
) -> Option<String> {
    if usage.total_tokens() > budget.max_total_tokens {
        return Some(format!(
            "token usage {} exceeded max_total_tokens ({})",
            usage.total_tokens(),
            budget.max_total_tokens
        ));
    }
    let cost = usage.estimated_cost_usd(prompt_rate, completion_rate);
    if cost > budget.max_cost_usd {
        return Some(format!(
            "estimated cost ${cost:.5} exceeded max_cost_usd (${:.5})",
            budget.max_cost_usd
        ));
    }
    None
}

fn evaluate_trial_expectations(
    expected: &ExpectedOutcomeSpec,
    transcript: &TrajectoryTranscript,
    early_status: Option<(TrialOutcomeStatus, String)>,
) -> TrialEvaluationSummary {
    if let Some((status, reason)) = early_status {
        return TrialEvaluationSummary {
            passed: false,
            score: 0.0,
            status,
            failures: vec![reason],
        };
    }

    let combined = transcript.combined_assistant_output();
    let final_out = transcript.final_output();
    let mut checks_total = 0usize;
    let mut checks_passed = 0usize;
    let mut failures = Vec::new();

    for req in &expected.required_substrings {
        checks_total += 1;
        if combined.contains(req) {
            checks_passed += 1;
        } else {
            failures.push(format!("missing required substring {req:?}"));
        }
    }

    for forb in &expected.forbidden_substrings {
        checks_total += 1;
        if !combined.contains(forb) {
            checks_passed += 1;
        } else {
            failures.push(format!("output contained forbidden substring {forb:?}"));
        }
    }

    for pat in &expected.required_regexes {
        checks_total += 1;
        match Regex::new(pat) {
            Ok(re) if re.is_match(&combined) => checks_passed += 1,
            Ok(_) => failures.push(format!("output did not match regex /{pat}/")),
            Err(err) => failures.push(format!("invalid expected regex /{pat}/: {err}")),
        }
    }

    if !expected.expected_json_fields.is_empty() {
        match serde_json::from_str::<Value>(final_out) {
            Ok(parsed_json) => {
                for (pointer_or_key, want_val) in &expected.expected_json_fields {
                    checks_total += 1;
                    let actual_val = if pointer_or_key.starts_with('/') {
                        parsed_json.pointer(pointer_or_key)
                    } else {
                        parsed_json.get(pointer_or_key)
                    };
                    if actual_val == Some(want_val) {
                        checks_passed += 1;
                    } else {
                        failures.push(format!(
                            "JSON field `{pointer_or_key}` expected {want_val}, got {actual_val:?}"
                        ));
                    }
                }
            }
            Err(err) => {
                checks_total += expected.expected_json_fields.len();
                failures.push(format!("final output is not valid JSON: {err}"));
            }
        }
    }

    for item in &transcript.invariant_report.checks {
        checks_total += 1;
        if item.passed {
            checks_passed += 1;
        } else {
            failures.push(format!("world invariant failed: {}", item.summary));
        }
    }

    let score = if checks_total == 0 {
        1.0
    } else {
        checks_passed as f64 / checks_total as f64
    };
    let passed = failures.is_empty() && score + 1e-9 >= expected.min_pass_score;

    TrialEvaluationSummary {
        passed,
        score,
        status: if passed {
            TrialOutcomeStatus::Passed
        } else {
            TrialOutcomeStatus::FailedExpectations
        },
        failures,
    }
}

fn cancelled_trial_result(spec: ExpandedTrialSpec) -> TrialExecutionResult {
    let transcript = TrajectoryTranscript {
        trial_id: spec.trial_id.clone(),
        suite_id: spec.suite_id.clone(),
        task_id: spec.task_id.clone(),
        variant_id: spec.variant_id.clone(),
        trial_index: spec.trial_index,
        seed: spec.seed,
        turns: Vec::new(),
        world_diff: WorldDiff {
            elapsed_virtual_ms: 0,
            fs_diff: Default::default(),
            outbound_messages_sent: 0,
            http_requests_made: 0,
            total_tool_calls: 0,
            failed_tool_calls: 0,
        },
        invariant_report: InvariantVerificationReport {
            all_passed: false,
            passed_count: 0,
            total_count: spec.task.expected.world_invariants.len(),
            checks: Vec::new(),
        },
        total_usage: TokenUsage::default(),
        total_cost_usd: 0.0,
        total_wall_latency_ms: 0.0,
    };
    TrialExecutionResult {
        spec,
        transcript,
        summary: TrialEvaluationSummary {
            passed: false,
            score: 0.0,
            status: TrialOutcomeStatus::Cancelled,
            failures: vec!["cancelled before execution".to_string()],
        },
    }
}
