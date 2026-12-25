//! OpenAI-Swarm Inspired Typed `HandoffRouter`, `ContextVariables`, Transcript Filters, and
//! Conditional Transfer Guards.

use std::collections::{BTreeMap, HashMap};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::a2a_swarm::error::{A2aError, A2aResult};
use crate::a2a_swarm::message::{Artifact, Message, MessageRole};
use crate::a2a_swarm::topology::{
    AgentId, AgentRoster, ExecutionStepTrace, SwarmTurnAction, SwarmTurnInput, TokenUsageDelta,
};

/// Strongly-typed value stored inside [`ContextVariables`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", content = "value", rename_all = "lowercase")]
pub enum ContextValue {
    /// UTF-8 string value.
    Text(String),
    /// Signed 64-bit integer.
    Int(i64),
    /// 64-bit floating-point number.
    Float(f64),
    /// Boolean flag.
    Bool(bool),
    /// Ordered list of strings.
    StringList(Vec<String>),
    /// Arbitrary structured JSON value.
    Json(Value),
}

impl ContextValue {
    /// Extracts a string slice if this value is [`ContextValue::Text`].
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(s) => Some(s.as_str()),
            _ => None,
        }
    }

    /// Extracts an `i64` if this value is [`ContextValue::Int`].
    pub const fn as_i64(&self) -> Option<i64> {
        match self {
            Self::Int(v) => Some(*v),
            _ => None,
        }
    }

    /// Extracts an `f64` (coercing `Int` to `f64` automatically).
    pub const fn as_f64(&self) -> Option<f64> {
        match self {
            Self::Float(v) => Some(*v),
            Self::Int(v) => Some(*v as f64),
            _ => None,
        }
    }

    /// Extracts a `bool` if this value is [`ContextValue::Bool`].
    pub const fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Renders a compact string representation suitable for prompt template interpolation.
    pub fn render_inline(&self) -> String {
        match self {
            Self::Text(s) => s.clone(),
            Self::Int(n) => n.to_string(),
            Self::Float(v) => format!("{v:.4}"),
            Self::Bool(b) => b.to_string(),
            Self::StringList(items) => items.join(", "),
            Self::Json(val) => val.to_string(),
        }
    }
}

/// Shared typed key-value context dictionary propagated across Swarm agent handoffs.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ContextVariables {
    entries: BTreeMap<String, ContextValue>,
}

impl ContextVariables {
    /// Creates an empty [`ContextVariables`] store.
    pub fn new() -> Self {
        Self::default()
    }

    /// Sets a UTF-8 string variable.
    pub fn set_text(&mut self, key: impl Into<String>, value: impl Into<String>) -> &mut Self {
        self.entries
            .insert(key.into(), ContextValue::Text(value.into()));
        self
    }

    /// Sets an integer variable.
    pub fn set_int(&mut self, key: impl Into<String>, value: i64) -> &mut Self {
        self.entries.insert(key.into(), ContextValue::Int(value));
        self
    }

    /// Sets a floating-point variable.
    pub fn set_float(&mut self, key: impl Into<String>, value: f64) -> &mut Self {
        self.entries.insert(key.into(), ContextValue::Float(value));
        self
    }

    /// Sets a boolean variable.
    pub fn set_bool(&mut self, key: impl Into<String>, value: bool) -> &mut Self {
        self.entries.insert(key.into(), ContextValue::Bool(value));
        self
    }

    /// Inserts a raw [`ContextValue`].
    pub fn insert(&mut self, key: impl Into<String>, value: ContextValue) {
        self.entries.insert(key.into(), value);
    }

    /// Looks up a variable by key.
    pub fn get(&self, key: &str) -> Option<&ContextValue> {
        self.entries.get(key)
    }

    /// Looks up a string variable by key.
    pub fn get_str(&self, key: &str) -> Option<&str> {
        self.entries.get(key).and_then(ContextValue::as_str)
    }

    /// Looks up an integer variable by key.
    pub fn get_i64(&self, key: &str) -> Option<i64> {
        self.entries.get(key).and_then(ContextValue::as_i64)
    }

    /// Looks up a boolean variable by key.
    pub fn get_bool(&self, key: &str) -> Option<bool> {
        self.entries.get(key).and_then(ContextValue::as_bool)
    }

    /// Merges all entries from `delta` into `self`, overwriting colliding keys.
    pub fn merge_from(&mut self, delta: &Self) {
        for (k, v) in &delta.entries {
            self.entries.insert(k.clone(), v.clone());
        }
    }

    /// Returns a redacted copy excluding any keys listed in `redacted_keys`.
    pub fn without_keys(&self, redacted_keys: &[String]) -> Self {
        let mut cloned = self.clone();
        for key in redacted_keys {
            cloned.entries.remove(key);
        }
        cloned
    }

    /// Asserts that every key in `required` exists in `self`.
    pub fn require_keys(&self, required: &[String]) -> A2aResult<()> {
        for key in required {
            if !self.entries.contains_key(key) {
                return Err(A2aError::Orchestration(format!(
                    "handoff precondition failed: missing required context variable `{key}`"
                )));
            }
        }
        Ok(())
    }

    /// Number of stored variables.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Returns `true` if empty.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Deterministic SHA-256 fingerprint of the current context dictionary (used to detect
    /// stagnant ping-pong handoff loops where neither context nor progress changes).
    pub fn fingerprint_hex(&self) -> String {
        let mut hasher = Sha256::new();
        if let Ok(bytes) = serde_json::to_vec(&self.entries) {
            hasher.update(&bytes);
        }
        format!("{:x}", hasher.finalize())
    }

    /// Iterates over all `(key, ContextValue)` entries in sorted order.
    pub fn iter(&self) -> impl Iterator<Item = (&String, &ContextValue)> {
        self.entries.iter()
    }
}

/// Controls how conversation history and context are projected across an agent handoff boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum HandoffTranscriptFilter {
    /// Pass the full conversation transcript and all context variables unchanged.
    FullTranscript,
    /// Retain only the first user message plus the most recent `last_n` turns.
    SlidingWindow {
        /// Number of trailing messages to preserve.
        last_n: usize,
    },
    /// Collapse prior messages into a single synthesized handoff briefing header.
    BriefingSummaryOnly,
    /// Redact specific sensitive context variable keys before invoking the target agent.
    RedactContextKeys {
        /// Context variable keys hidden from the target agent.
        keys: Vec<String>,
    },
}

impl HandoffTranscriptFilter {
    /// Projects `(history, context)` according to this filter policy.
    pub fn apply(
        &self,
        history: &[Message],
        context: &ContextVariables,
        from_agent: &str,
        reason: Option<&str>,
    ) -> (Vec<Message>, ContextVariables) {
        match self {
            Self::FullTranscript => (history.to_vec(), context.clone()),
            Self::SlidingWindow { last_n } => {
                let cap = (*last_n).max(1);
                if history.len() <= cap + 1 {
                    return (history.to_vec(), context.clone());
                }
                let mut out = Vec::with_capacity(cap + 1);
                out.push(history[0].clone());
                out.extend_from_slice(&history[history.len() - cap..]);
                (out, context.clone())
            }
            Self::BriefingSummaryOnly => {
                let latest_note = history
                    .last()
                    .map(Message::combined_text)
                    .unwrap_or_default();
                let briefing = format!(
                    "[Handoff from `{from_agent}` | reason: {}]\nLatest summary: {latest_note}",
                    reason.unwrap_or("unspecified")
                );
                (vec![Message::user_text(briefing)], context.clone())
            }
            Self::RedactContextKeys { keys } => (history.to_vec(), context.without_keys(keys)),
        }
    }
}

/// Declarative guard predicate evaluated on [`ContextVariables`] before permitting a handoff edge.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum HandoffGuard {
    /// Unconditionally permitted.
    AllowAll,
    /// Requires all listed context keys to be present.
    RequireContextKeys(Vec<String>),
    /// Requires `context[key] == expected`.
    ContextEquals {
        /// Context variable key.
        key: String,
        /// Expected value.
        expected: ContextValue,
    },
    /// Requires numeric `context[key] >= threshold`.
    NumericAtLeast {
        /// Context variable key.
        key: String,
        /// Minimum inclusive threshold.
        threshold: f64,
    },
}

impl HandoffGuard {
    /// Evaluates whether `context` satisfies this guard, returning a descriptive error on failure.
    pub fn evaluate(&self, context: &ContextVariables) -> A2aResult<()> {
        match self {
            Self::AllowAll => Ok(()),
            Self::RequireContextKeys(keys) => context.require_keys(keys),
            Self::ContextEquals { key, expected } => {
                let actual = context.get(key).ok_or_else(|| {
                    A2aError::Orchestration(format!(
                        "handoff guard rejected: missing context key `{key}`"
                    ))
                })?;
                if actual != expected {
                    return Err(A2aError::Orchestration(format!(
                        "handoff guard rejected: context `{key}` value {:?} != {:?}",
                        actual, expected
                    )));
                }
                Ok(())
            }
            Self::NumericAtLeast { key, threshold } => {
                let actual = context
                    .get(key)
                    .and_then(ContextValue::as_f64)
                    .ok_or_else(|| {
                        A2aError::Orchestration(format!(
                            "handoff guard rejected: `{key}` is missing or non-numeric"
                        ))
                    })?;
                if actual < *threshold {
                    return Err(A2aError::Orchestration(format!(
                        "handoff guard rejected: `{key}`={actual} < threshold {threshold}"
                    )));
                }
                Ok(())
            }
        }
    }
}

/// Directed typed handoff edge `from_agent -> to_agent` with guard, filter, and context patches.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffEdgePolicy {
    /// Source agent ID (`"*"` matches any source agent).
    pub from_agent: String,
    /// Target agent ID.
    pub to_agent: AgentId,
    /// Precondition guard evaluated against current [`ContextVariables`].
    pub guard: HandoffGuard,
    /// Transcript and context projection applied across this transition.
    pub filter: HandoffTranscriptFilter,
    /// Static context variables injected automatically when traversing this edge.
    pub inject_context: ContextVariables,
}

impl HandoffEdgePolicy {
    /// Creates a new handoff edge policy with `AllowAll` guard and `FullTranscript` filter.
    pub fn new(from_agent: impl Into<String>, to_agent: impl Into<String>) -> Self {
        Self {
            from_agent: from_agent.into(),
            to_agent: to_agent.into(),
            guard: HandoffGuard::AllowAll,
            filter: HandoffTranscriptFilter::FullTranscript,
            inject_context: ContextVariables::new(),
        }
    }

    /// Attaches a [`HandoffGuard`] precondition.
    pub fn with_guard(mut self, guard: HandoffGuard) -> Self {
        self.guard = guard;
        self
    }

    /// Attaches a [`HandoffTranscriptFilter`].
    pub fn with_filter(mut self, filter: HandoffTranscriptFilter) -> Self {
        self.filter = filter;
        self
    }

    /// Injects additional context variables whenever this edge fires.
    pub fn with_injected_context(mut self, ctx: ContextVariables) -> Self {
        self.inject_context = ctx;
        self
    }
}

/// Safety and loop-prevention configuration for [`HandoffRouter`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffRouterConfig {
    /// Maximum number of agent-to-agent transfers permitted in a single run.
    pub max_handoffs: usize,
    /// If `true`, only explicitly registered [`HandoffEdgePolicy`] edges are permitted.
    pub strict_allowlist: bool,
    /// Whether an agent is allowed to hand off directly to itself.
    pub allow_self_handoff: bool,
    /// Maximum consecutive `A -> B -> A` oscillations allowed when context fingerprint is unchanged.
    pub max_stagnant_bounces: usize,
}

impl Default for HandoffRouterConfig {
    fn default() -> Self {
        Self {
            max_handoffs: 12,
            strict_allowlist: false,
            allow_self_handoff: false,
            max_stagnant_bounces: 2,
        }
    }
}

/// Audit record of a single completed handoff transition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffHopRecord {
    /// Zero-based hop index.
    pub hop_index: usize,
    /// Source agent ID.
    pub from_agent: AgentId,
    /// Target agent ID.
    pub to_agent: AgentId,
    /// Optional reason provided by the handing-off agent.
    pub reason: Option<String>,
    /// Context fingerprint after applying updates.
    pub context_fingerprint: String,
}

/// Final outcome returned by [`HandoffRouter::run`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HandoffRunResult {
    /// Agent that produced the final response.
    pub final_agent_id: AgentId,
    /// Final response message.
    pub final_message: Message,
    /// Accumulated artifacts emitted across all hops.
    pub artifacts: Vec<Artifact>,
    /// Full chronological transcript across all hops.
    pub transcript: Vec<Message>,
    /// Final merged [`ContextVariables`].
    pub context: ContextVariables,
    /// Ordered audit trail of agent-to-agent transfers.
    pub hops: Vec<HandoffHopRecord>,
    /// Per-turn execution trace records.
    pub traces: Vec<ExecutionStepTrace>,
    /// Aggregated token, cost, and latency metrics.
    pub total_usage: TokenUsageDelta,
}

/// Executes OpenAI-Swarm style multi-hop typed agent handoffs over an [`AgentRoster`].
#[derive(Clone)]
pub struct HandoffRouter {
    roster: AgentRoster,
    config: HandoffRouterConfig,
    edges: HashMap<(String, String), HandoffEdgePolicy>,
     fallback_routing_rules: Vec<(String, AgentId)>,
}

impl HandoffRouter {
    /// Creates a new [`HandoffRouter`] bound to `roster`.
    pub fn new(roster: AgentRoster, config: HandoffRouterConfig) -> Self {
        Self {
            roster,
            config,
            edges: HashMap::new(),
            fallback_routing_rules: Vec::new(),
        }
    }

    /// Registers a governed [`HandoffEdgePolicy`].
    pub fn add_edge_policy(&mut self, policy: HandoffEdgePolicy) -> A2aResult<()> {
        if policy.from_agent != "*" {
            let _ = self.roster.require(&policy.from_agent)?;
        }
        let _ = self.roster.require(&policy.to_agent)?;
        self.edges.insert(
            (policy.from_agent.clone(), policy.to_agent.clone()),
            policy,
        );
        Ok(())
    }

    /// Registers a keyword triage rule used by [`HandoffRouter::triage_entry_agent`].
    pub fn add_keyword_triage_rule(
        &mut self,
        keyword: impl Into<String>,
        target_agent: impl Into<String>,
    ) -> A2aResult<()> {
        let target = target_agent.into();
        let _ = self.roster.require(&target)?;
        self.fallback_routing_rules
            .push((keyword.into().to_ascii_lowercase(), target));
        Ok(())
    }

    /// Selects an entry agent by matching prompt keywords or skill tags, falling back to `default_agent`.
    pub fn triage_entry_agent(&self, prompt: &str, default_agent: &str) -> A2aResult<AgentId> {
        let lower = prompt.to_ascii_lowercase();
        for (kw, target) in &self.fallback_routing_rules {
            if lower.contains(kw) {
                return Ok(target.clone());
            }
        }
        let mut best: Option<(usize, AgentId)> = None;
        for (agent_id, agent) in self.roster.iter() {
            let hits = agent
                .skills()
                .iter()
                .flat_map(|s| s.tags.iter())
                .filter(|tag| lower.contains(&tag.to_ascii_lowercase()))
                .count();
            if hits > 0 && best.as_ref().is_none_or(|(b, _)| hits > *b) {
                best = Some((hits, agent_id.clone()));
            }
        }
        if let Some((_, matched_id)) = best {
            return Ok(matched_id);
        }
        let _ = self.roster.require(default_agent)?;
        Ok(default_agent.to_owned())
    }

    /// Runs the handoff execution loop starting at `entry_agent_id` until an agent responds
    /// normally (`Respond` / `Terminate`) or a guard/limit trips.
    pub async fn run(
        &self,
        entry_agent_id: &str,
        initial_message: Message,
        mut context: ContextVariables,
    ) -> A2aResult<HandoffRunResult> {
        let mut active_agent_id = entry_agent_id.to_owned();
        let _ = self.roster.require(&active_agent_id)?;

        let mut full_transcript = vec![initial_message.clone()];
        let mut visible_history = full_transcript.clone();
        let mut visible_context = context.clone();
        let mut current_instruction = initial_message;
        let mut artifacts = Vec::new();
        let mut hops = Vec::new();
        let mut traces = Vec::new();
        let mut total_usage = TokenUsageDelta::default();
        let mut stagnant_bounces = 0_usize;
        let mut last_pair_and_hash: Option<(String, String, String)> = None;

        for step_idx in 0..=self.config.max_handoffs {
            let agent = self.roster.require(&active_agent_id)?;
            let turn_input = SwarmTurnInput {
                turn_index: step_idx,
                instruction: current_instruction.clone(),
                visible_history: visible_history.clone(),
                context: visible_context.clone(),
                upstream_outputs: BTreeMap::new(),
            };

            let turn_output = agent.execute_turn(turn_input).await?;
            total_usage.accumulate(turn_output.usage);
            context.merge_from(&turn_output.context_updates);
            artifacts.extend(turn_output.artifacts.clone());
            full_transcript.push(turn_output.message.clone());
            traces.push(ExecutionStepTrace::from_output(
                step_idx,
                "handoff",
                &turn_output,
            ));

            match turn_output.action {
                SwarmTurnAction::Respond | SwarmTurnAction::Terminate { .. } => {
                    return Ok(HandoffRunResult {
                        final_agent_id: active_agent_id,
                        final_message: turn_output.message,
                        artifacts,
                        transcript: full_transcript,
                        context,
                        hops,
                        traces,
                        total_usage,
                    });
                }
                SwarmTurnAction::Handoff {
                    target_agent,
                    reason,
                } => {
                    if step_idx >= self.config.max_handoffs {
                        return Err(A2aError::Orchestration(format!(
                            "handoff limit ({}) exceeded transferring `{active_agent_id}` -> `{target_agent}`",
                            self.config.max_handoffs
                        )));
                    }
                    if !self.config.allow_self_handoff && target_agent == active_agent_id {
                        return Err(A2aError::Orchestration(format!(
                            "self-handoff `{active_agent_id}` -> `{target_agent}` is disallowed"
                        )));
                    }
                    let _ = self.roster.require(&target_agent)?;

                    let policy = self
                        .edges
                        .get(&(active_agent_id.clone(), target_agent.clone()))
                        .or_else(|| self.edges.get(&("*".to_owned(), target_agent.clone())));

                    if self.config.strict_allowlist && policy.is_none() {
                        return Err(A2aError::Orchestration(format!(
                            "handoff `{active_agent_id}` -> `{target_agent}` is not in strict edge allowlist"
                        )));
                    }

                    let filter = if let Some(pol) = policy {
                        pol.guard.evaluate(&context)?;
                        context.merge_from(&pol.inject_context);
                        &pol.filter
                    } else {
                        &HandoffTranscriptFilter::FullTranscript
                    };

                    let ctx_hash = context.fingerprint_hex();
                    if let Some((prev_from, prev_to, prev_hash)) = &last_pair_and_hash
                        && prev_from == &target_agent
                        && prev_to == &active_agent_id
                        && prev_hash == &ctx_hash
                    {
                        stagnant_bounces += 1;
                        if stagnant_bounces > self.config.max_stagnant_bounces {
                            return Err(A2aError::Orchestration(format!(
                                "stagnant ping-pong handoff loop detected between `{active_agent_id}` and `{target_agent}`"
                            )));
                        }
                    } else {
                        stagnant_bounces = 0;
                    }
                    last_pair_and_hash = Some((
                        active_agent_id.clone(),
                        target_agent.clone(),
                        ctx_hash.clone(),
                    ));

                    let (proj_hist, proj_ctx) = filter.apply(
                        &full_transcript,
                        &context,
                        &active_agent_id,
                        reason.as_deref(),
                    );
                    visible_history = proj_hist;
                    visible_context = proj_ctx;

                    let handoff_text = turn_output.message.combined_text();
                    current_instruction = Message::with_parts(
                        MessageRole::User,
                        turn_output.message.parts.clone(),
                    );
                    if handoff_text.is_empty()
                        && let Some(r) = &reason
                    {
                        current_instruction = Message::user_text(r.clone());
                    }

                    hops.push(HandoffHopRecord {
                        hop_index: hops.len(),
                        from_agent: active_agent_id,
                        to_agent: target_agent.clone(),
                        reason,
                        context_fingerprint: ctx_hash,
                    });
                    active_agent_id = target_agent;
                }
            }
        }

        Err(A2aError::Orchestration(
            "handoff execution terminated without final response".to_owned(),
        ))
    }
}
