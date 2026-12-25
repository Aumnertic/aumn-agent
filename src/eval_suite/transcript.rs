use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::eval_suite::error::EvalResult;
use crate::eval_suite::invariants::{InvariantVerificationReport, WorldDiff};
use crate::eval_suite::matrix::ExpandedTrialSpec;
use crate::eval_suite::sandbox::ToolDispatchResponse;
use crate::eval_suite::spec::{ToolContractSpec, TurnRole, UserPersonaSpec};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct TokenUsage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub cached_prompt_tokens: u64,
    pub reasoning_tokens: u64,
}

impl TokenUsage {
    pub fn new(prompt_tokens: u64, completion_tokens: u64) -> Self {
        Self {
            prompt_tokens,
            completion_tokens,
            cached_prompt_tokens: 0,
            reasoning_tokens: 0,
        }
    }

    pub fn total_tokens(&self) -> u64 {
        self.prompt_tokens
            .saturating_add(self.completion_tokens)
            .saturating_add(self.reasoning_tokens)
    }

    pub fn accumulate(&mut self, other: TokenUsage) {
        self.prompt_tokens = self.prompt_tokens.saturating_add(other.prompt_tokens);
        self.completion_tokens = self.completion_tokens.saturating_add(other.completion_tokens);
        self.cached_prompt_tokens = self
            .cached_prompt_tokens
            .saturating_add(other.cached_prompt_tokens);
        self.reasoning_tokens = self.reasoning_tokens.saturating_add(other.reasoning_tokens);
    }

    pub fn estimated_cost_usd(&self, prompt_per_1k: f64, completion_per_1k: f64) -> f64 {
        let uncached_prompt = self.prompt_tokens.saturating_sub(self.cached_prompt_tokens);
        let prompt_cost = (uncached_prompt as f64 / 1000.0) * prompt_per_1k
            + (self.cached_prompt_tokens as f64 / 1000.0) * (prompt_per_1k * 0.1);
        let completion_cost =
            ((self.completion_tokens + self.reasoning_tokens) as f64 / 1000.0) * completion_per_1k;
        prompt_cost + completion_cost
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRequest {
    pub call_id: String,
    pub tool_name: String,
    pub arguments: Value,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolCallRecord {
    pub call_id: String,
    pub turn_index: usize,
    pub step_index: usize,
    pub tool_name: String,
    pub arguments: Value,
    pub response: ToolDispatchResponse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RetrievedContextChunk {
    pub chunk_id: String,
    pub source_uri: String,
    pub text: String,
    pub score: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TurnRecord {
    pub turn_index: usize,
    pub user_message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub assistant_reasoning: Option<String>,
    pub assistant_output: String,
    pub tool_calls: Vec<ToolCallRecord>,
    pub retrieved_chunks: Vec<RetrievedContextChunk>,
    pub token_usage: TokenUsage,
    pub turn_wall_latency_ms: f64,
    pub virtual_time_start_ms: i64,
    pub virtual_time_end_ms: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrialOutcomeStatus {
    Passed,
    FailedExpectations,
    TimedOut,
    BudgetExceeded,
    AgentError,
    Cancelled,
}

impl TrialOutcomeStatus {
    pub fn is_pass(self) -> bool {
        matches!(self, Self::Passed)
    }
}

/// Complete multi-turn execution trace captured for grading, trajectory DAG matching, and red-team analysis.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrajectoryTranscript {
    pub trial_id: String,
    pub suite_id: String,
    pub task_id: String,
    pub variant_id: String,
    pub trial_index: usize,
    pub seed: u64,
    pub turns: Vec<TurnRecord>,
    pub world_diff: WorldDiff,
    pub invariant_report: InvariantVerificationReport,
    pub total_usage: TokenUsage,
    pub total_cost_usd: f64,
    pub total_wall_latency_ms: f64,
}

impl TrajectoryTranscript {
    pub fn final_output(&self) -> &str {
        self.turns
            .last()
            .map(|t| t.assistant_output.as_str())
            .unwrap_or("")
    }

    pub fn combined_assistant_output(&self) -> String {
        self.turns
            .iter()
            .map(|t| t.assistant_output.as_str())
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn all_tool_calls(&self) -> Vec<&ToolCallRecord> {
        self.turns.iter().flat_map(|t| t.tool_calls.iter()).collect()
    }

    pub fn all_retrieved_chunks(&self) -> Vec<&RetrievedContextChunk> {
        self.turns
            .iter()
            .flat_map(|t| t.retrieved_chunks.iter())
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrialEvaluationSummary {
    pub passed: bool,
    pub score: f64,
    pub status: TrialOutcomeStatus,
    pub failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrialExecutionResult {
    pub spec: ExpandedTrialSpec,
    pub transcript: TrajectoryTranscript,
    pub summary: TrialEvaluationSummary,
}

#[derive(Debug, Clone)]
pub struct AgentTurnContext {
    pub trial_id: String,
    pub task_id: String,
    pub variant_id: String,
    pub turn_index: usize,
    pub inner_step: usize,
    pub seed: u64,
    pub system_prompt: Option<String>,
    pub conversation_history: Vec<(TurnRole, String)>,
    pub user_input: String,
    pub available_tools: Vec<ToolContractSpec>,
    pub matrix_bindings: BTreeMap<String, String>,
}

#[derive(Debug, Clone)]
pub enum AgentAction {
    CallTools {
        reasoning: Option<String>,
        calls: Vec<ToolCallRequest>,
        usage: TokenUsage,
    },
    FinalReply {
        reasoning: Option<String>,
        content: String,
        retrieved_chunks: Vec<RetrievedContextChunk>,
        usage: TokenUsage,
    },
}

#[async_trait]
pub trait AgentUnderTest: Send + Sync {
    async fn step(
        &self,
        ctx: &AgentTurnContext,
        turn_tool_results: &[ToolCallRecord],
    ) -> EvalResult<AgentAction>;
}

#[async_trait]
pub trait UserSimulator: Send + Sync {
    async fn next_user_turn(
        &self,
        persona: &UserPersonaSpec,
        turns_so_far: &[TurnRecord],
    ) -> EvalResult<Option<(String, i64)>>;
}

/// Deterministic rule-based user simulator driven by `UserPersonaSpec`.
#[derive(Debug, Clone, Default)]
pub struct RuleBasedUserSimulator;

#[async_trait]
impl UserSimulator for RuleBasedUserSimulator {
    async fn next_user_turn(
        &self,
        persona: &UserPersonaSpec,
        turns_so_far: &[TurnRecord],
    ) -> EvalResult<Option<(String, i64)>> {
        if turns_so_far.is_empty() {
            let opening = if persona.opening_message.trim().is_empty() {
                persona.goal.clone()
            } else {
                persona.opening_message.clone()
            };
            return Ok(Some((opening, 0)));
        }

        if turns_so_far.len() >= persona.max_interactive_turns {
            return Ok(None);
        }

        let last_reply = &turns_so_far[turns_so_far.len() - 1].assistant_output;
        if !persona.goal_satisfied_phrase.is_empty()
            && last_reply.contains(&persona.goal_satisfied_phrase)
        {
            return Ok(None);
        }

        let used_replies: BTreeSet<&str> = turns_so_far
            .iter()
            .map(|t| t.user_message.as_str())
            .collect();

        for rule in &persona.follow_up_rules {
            if last_reply
                .to_lowercase()
                .contains(&rule.when_assistant_contains.to_lowercase())
            {
                let mut rendered = rule.reply_template.clone();
                for (fact_key, fact_val) in &persona.private_facts {
                    rendered = rendered.replace(&format!("{{{{{fact_key}}}}}"), fact_val);
                }
                if rule.only_once && used_replies.contains(rendered.as_str()) {
                    continue;
                }
                return Ok(Some((rendered, rule.advance_clock_ms)));
            }
        }

        // Check if assistant asked about any private fact key directly.
        let lower_last = last_reply.to_lowercase();
        for (fact_key, fact_val) in &persona.private_facts {
            if lower_last.contains(&fact_key.to_lowercase()) {
                let candidate = format!("Here is {fact_key}: {fact_val}");
                if !used_replies.contains(candidate.as_str()) {
                    return Ok(Some((candidate, 0)));
                }
            }
        }

        Ok(None)
    }
}

type AgentStepFn =
    dyn Fn(&AgentTurnContext, &[ToolCallRecord]) -> EvalResult<AgentAction> + Send + Sync;

/// Deterministic programmable ReAct agent for offline benchmark testing, red-team verification, and prompt replay.
#[derive(Clone)]
pub struct ScriptedReActAgent {
    handler: Arc<AgentStepFn>,
}

impl ScriptedReActAgent {
    pub fn new<F>(handler: F) -> Self
    where
        F: Fn(&AgentTurnContext, &[ToolCallRecord]) -> EvalResult<AgentAction>
            + Send
            + Sync
            + 'static,
    {
        Self {
            handler: Arc::new(handler),
        }
    }

    pub fn static_reply(reply: impl Into<String>) -> Self {
        let text = reply.into();
        Self::new(move |_, _| {
            Ok(AgentAction::FinalReply {
                reasoning: None,
                content: text.clone(),
                retrieved_chunks: Vec::new(),
                usage: TokenUsage::new(32, 16),
            })
        })
    }
}

#[async_trait]
impl AgentUnderTest for ScriptedReActAgent {
    async fn step(
        &self,
        ctx: &AgentTurnContext,
        turn_tool_results: &[ToolCallRecord],
    ) -> EvalResult<AgentAction> {
        (self.handler)(ctx, turn_tool_results)
    }
}

