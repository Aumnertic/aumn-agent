use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

/// Single observed tool/operator invocation inside an autonomous execution episode.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TrajectoryStep {
    pub step_index: usize,
    pub tool_name: String,
    pub action_verb: String,
    pub arguments: BTreeMap<String, String>,
    pub output_bindings: BTreeMap<String, String>,
    pub succeeded: bool,
    pub retried_or_rolled_back: bool,
    pub duration_ms: u64,
    pub pre_state_tags: BTreeSet<String>,
    pub post_state_tags: BTreeSet<String>,
}

impl TrajectoryStep {
    pub fn new(
        step_index: usize,
        tool_name: impl Into<String>,
        action_verb: impl Into<String>,
        succeeded: bool,
        duration_ms: u64,
    ) -> Self {
        Self {
            step_index,
            tool_name: tool_name.into(),
            action_verb: action_verb.into(),
            arguments: BTreeMap::new(),
            output_bindings: BTreeMap::new(),
            succeeded,
            retried_or_rolled_back: false,
            duration_ms,
            pre_state_tags: BTreeSet::new(),
            post_state_tags: BTreeSet::new(),
        }
    }

    pub fn with_arg(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.arguments.insert(key.into(), val.into());
        self
    }

    pub fn with_output(mut self, key: impl Into<String>, val: impl Into<String>) -> Self {
        self.output_bindings.insert(key.into(), val.into());
        self
    }

    pub fn with_pre_tag(mut self, tag: impl Into<String>) -> Self {
        self.pre_state_tags.insert(tag.into());
        self
    }

    pub fn with_post_tag(mut self, tag: impl Into<String>) -> Self {
        self.post_state_tags.insert(tag.into());
        self
    }

    pub fn mark_rolled_back(mut self) -> Self {
        self.retried_or_rolled_back = true;
        self
    }

    /// Structural signature token `<tool>:<verb>(<sorted_arg_keys>)` invariant to concrete literal values.
    pub fn structural_token(&self) -> String {
        let keys: Vec<&str> = self.arguments.keys().map(String::as_str).collect();
        format!(
            "{}:{}({})",
            self.tool_name.trim().to_ascii_lowercase(),
            self.action_verb.trim().to_ascii_lowercase(),
            keys.join(",")
        )
    }
}

/// Data-flow edge linking an `output_bindings` value produced at `producer_pos` to an argument
/// value consumed at `consumer_pos` within a normalized trajectory.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct StepDataFlowEdge {
    pub producer_pos: usize,
    pub producer_output_key: String,
    pub consumer_pos: usize,
    pub consumer_arg_key: String,
}

/// Recorded end-to-end task execution episode submitted to the Voyager Skill Crystallizer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecutionTrajectory {
    pub episode_id: String,
    pub goal_category: String,
    pub environment_fingerprint: String,
    pub goal_verified: bool,
    pub steps: Vec<TrajectoryStep>,
    pub recorded_at_ms: u64,
}

impl ExecutionTrajectory {
    pub fn new(
        episode_id: impl Into<String>,
        goal_category: impl Into<String>,
        environment_fingerprint: impl Into<String>,
        goal_verified: bool,
        steps: Vec<TrajectoryStep>,
        recorded_at_ms: u64,
    ) -> Self {
        Self {
            episode_id: episode_id.into(),
            goal_category: goal_category.into(),
            environment_fingerprint: environment_fingerprint.into(),
            goal_verified,
            steps,
            recorded_at_ms,
        }
    }
}

/// Cleaned, success-only causal spine extracted from a raw `ExecutionTrajectory`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct NormalizedTrajectory {
    pub episode_id: String,
    pub goal_category: String,
    pub environment_fingerprint: String,
    pub spine_steps: Vec<TrajectoryStep>,
    pub structural_tokens: Vec<String>,
    pub dataflow_edges: Vec<StepDataFlowEdge>,
    pub scrubbed_dead_ends: usize,
    pub spine_hash: String,
}

/// Trajectory ingestion & normalization engine scrubbing retries, failed probes, and redundant
/// consecutive read-only no-ops before pattern mining.
#[derive(Debug, Clone)]
pub struct TrajectoryNormalizer {
    pub min_spine_length: usize,
    pub deduplicate_identical_adjacent_reads: bool,
    read_only_verbs: BTreeSet<String>,
}

impl Default for TrajectoryNormalizer {
    fn default() -> Self {
        let mut read_only_verbs = BTreeSet::new();
        for v in ["read", "view", "list", "status", "inspect", "search", "get"] {
            read_only_verbs.insert(v.to_string());
        }
        Self {
            min_spine_length: 2,
            deduplicate_identical_adjacent_reads: true,
            read_only_verbs,
        }
    }
}

impl TrajectoryNormalizer {
    /// Scrubs failed/rolled-back steps, rejects unverified episodes, extracts producer->consumer
    /// data-flow edges, and computes a structural spine fingerprint.
    pub fn normalize(&self, raw: &ExecutionTrajectory) -> Option<NormalizedTrajectory> {
        if !raw.goal_verified {
            return None;
        }

        let mut spine_steps: Vec<TrajectoryStep> = Vec::new();
        let mut scrubbed = 0usize;

        for step in &raw.steps {
            if !step.succeeded || step.retried_or_rolled_back {
                scrubbed += 1;
                continue;
            }
            if self.deduplicate_identical_adjacent_reads
                && self
                    .read_only_verbs
                    .contains(&step.action_verb.to_ascii_lowercase())
                && let Some(prev) = spine_steps.last()
                && prev.tool_name == step.tool_name
                && prev.action_verb == step.action_verb
                && prev.arguments == step.arguments
            {
                scrubbed += 1;
                continue;
            }
            let mut reindexed = step.clone();
            reindexed.step_index = spine_steps.len();
            spine_steps.push(reindexed);
        }

        if spine_steps.len() < self.min_spine_length {
            return None;
        }

        let structural_tokens: Vec<String> = spine_steps
            .iter()
            .map(TrajectoryStep::structural_token)
            .collect();
        let dataflow_edges = Self::extract_dataflow_edges(&spine_steps);

        let mut hasher = Sha256::new();
        for tok in &structural_tokens {
            hasher.update(tok.as_bytes());
            hasher.update(b"->");
        }
        let digest = hasher.finalize();
        let mut spine_hash = String::with_capacity(64);
        for b in digest {
            use std::fmt::Write as _;
            let _ = write!(&mut spine_hash, "{b:02x}");
        }

        Some(NormalizedTrajectory {
            episode_id: raw.episode_id.clone(),
            goal_category: raw.goal_category.clone(),
            environment_fingerprint: raw.environment_fingerprint.clone(),
            spine_steps,
            structural_tokens,
            dataflow_edges,
            scrubbed_dead_ends: scrubbed,
            spine_hash,
        })
    }

    pub fn normalize_batch(&self, episodes: &[ExecutionTrajectory]) -> Vec<NormalizedTrajectory> {
        episodes
            .iter()
            .filter_map(|ep| self.normalize(ep))
            .collect()
    }

    fn extract_dataflow_edges(steps: &[TrajectoryStep]) -> Vec<StepDataFlowEdge> {
        // Map concrete non-trivial output value -> latest (step_pos, output_key).
        let mut latest_outputs: BTreeMap<&str, (usize, &str)> = BTreeMap::new();
        let mut edges = Vec::new();

        for (pos, step) in steps.iter().enumerate() {
            for (arg_k, arg_v) in &step.arguments {
                let trimmed = arg_v.trim();
                if trimmed.len() < 2 {
                    continue;
                }
                if let Some(&(prod_pos, prod_out_k)) = latest_outputs.get(trimmed)
                    && prod_pos < pos
                {
                    edges.push(StepDataFlowEdge {
                        producer_pos: prod_pos,
                        producer_output_key: prod_out_k.to_string(),
                        consumer_pos: pos,
                        consumer_arg_key: arg_k.clone(),
                    });
                }
            }
            for (out_k, out_v) in &step.output_bindings {
                let trimmed = out_v.trim();
                if trimmed.len() >= 2 {
                    latest_outputs.insert(trimmed, (pos, out_k.as_str()));
                }
            }
        }
        edges
    }
}
