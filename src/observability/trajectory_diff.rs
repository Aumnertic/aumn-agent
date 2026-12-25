//! Step-by-Step Agent Trajectory Diff Analyzer (`TrajectoryDiffAnalyzer`).
//!
//! Compares two agent execution runs (from `VcrCassette` recordings or `AssembledTrace`
//! trees) using Longest Common Subsequence (LCS) dynamic-programming step alignment,
//! character-trigram Sørensen-Dice text similarity, tool-argument structural diffs,
//! and token/latency regression scoring.

use std::collections::HashSet;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::observability::collector::{AssembledSpanNode, AssembledTrace};
use crate::observability::time_travel::{StateFieldMutation, diff_json_values};
use crate::observability::vcr_cassette::{CassettePayload, VcrCassette};

/// Normalized step projected from either a `VcrCassette` or an `AssembledTrace` for cross-run diffing.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryStep {
    pub index: usize,
    /// Alignment signature (e.g. `"llm:claude-sonnet-4"`, `"tool:web_search"`, `"handoff:verifier"`).
    pub action_key: String,
    pub payload_fingerprint: String,
    pub arguments_json: Option<Value>,
    pub output_text: String,
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub duration_micros: u64,
    pub is_error: bool,
}

impl TrajectoryStep {
    pub const fn total_tokens(&self) -> u64 {
        self.input_tokens.saturating_add(self.output_tokens)
    }
}

/// Classification of an aligned step pair in a trajectory comparison.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum StepAlignmentKind {
    /// Identical action and identical request/payload fingerprint.
    ExactMatch,
    /// Same action (`tool:web_search` or `llm:gpt-4.1`) with modified arguments, prompt, or output.
    ModifiedStep,
    /// Step present only in baseline run (removed in candidate run).
    RemovedFromBaseline,
    /// Step added only in candidate run (extra tool call / extra retry loop).
    InsertedInCandidate,
}

/// Detailed diff entry for a single aligned position along the baseline vs candidate trajectory.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct AlignedStepDiff {
    pub kind: StepAlignmentKind,
    pub baseline_index: Option<usize>,
    pub candidate_index: Option<usize>,
    pub action_key: String,
    pub output_similarity: f64,
    pub argument_mutations: Vec<StateFieldMutation>,
    pub token_delta: i64,
    pub duration_delta_micros: i64,
    pub error_transition: Option<(bool, bool)>,
}

/// High-level trajectory comparison & regression verdict between two runs.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TrajectoryDiffReport {
    pub baseline_steps: usize,
    pub candidate_steps: usize,
    pub exact_matches: usize,
    pub modified_steps: usize,
    pub inserted_steps: usize,
    pub removed_steps: usize,
    /// Normalized LCS action sequence similarity in `[0.0, 1.0]`.
    pub sequence_similarity: f64,
    /// Mean Sørensen-Dice trigram output similarity across matched/modified steps in `[0.0, 1.0]`.
    pub mean_output_similarity: f64,
    pub first_divergence_step: Option<usize>,
    pub baseline_total_tokens: u64,
    pub candidate_total_tokens: u64,
    pub net_token_delta: i64,
    pub baseline_total_duration_micros: u64,
    pub candidate_total_duration_micros: u64,
    pub net_duration_delta_micros: i64,
    pub baseline_errors: usize,
    pub candidate_errors: usize,
    pub aligned_steps: Vec<AlignedStepDiff>,
}

impl TrajectoryDiffReport {
    pub fn has_behavioral_divergence(&self) -> bool {
        self.first_divergence_step.is_some()
    }
}

/// Compute character 3-gram Sørensen-Dice similarity (`2 * |A ∩ B| / (|A| + |B|)`) in `[0.0, 1.0]`.
/// Safely operates on Unicode `char` windows so CJK and emoji strings never split UTF-8 bytes.
pub fn trigram_similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let a_trimmed = a.trim();
    let b_trimmed = b.trim();
    if a_trimmed.is_empty() || b_trimmed.is_empty() {
        return 0.0;
    }
    let grams_a = char_trigrams(a_trimmed);
    let grams_b = char_trigrams(b_trimmed);
    if grams_a.is_empty() && grams_b.is_empty() {
        return 1.0;
    }
    let inter = grams_a.intersection(&grams_b).count();
    (2.0 * (inter as f64)) / ((grams_a.len() + grams_b.len()) as f64)
}

fn char_trigrams(s: &str) -> HashSet<[char; 3]> {
    let chars: Vec<char> = s.chars().collect();
    if chars.is_empty() {
        return HashSet::new();
    }
    if chars.len() < 3 {
        let mut pad = ['\0'; 3];
        for (i, &c) in chars.iter().enumerate() {
            pad[i] = c;
        }
        return HashSet::from([pad]);
    }
    chars
        .windows(3)
        .map(|w| [w[0], w[1], w[2]])
        .collect()
}

/// Project a `VcrCassette` into a normalized sequence of `TrajectoryStep` items.
pub fn steps_from_cassette(cassette: &VcrCassette) -> Vec<TrajectoryStep> {
    cassette
        .entries
        .iter()
        .enumerate()
        .map(|(idx, entry)| match &entry.payload {
            CassettePayload::LlmInteraction(llm) => TrajectoryStep {
                index: idx,
                action_key: format!("llm:{}", llm.model.to_ascii_lowercase()),
                payload_fingerprint: llm.request_fingerprint.clone(),
                arguments_json: serde_json::to_value(&llm.messages).ok(),
                output_text: llm.assembled_output_text.clone(),
                input_tokens: llm.usage.input_tokens,
                output_tokens: llm.usage.output_tokens,
                duration_micros: llm.duration_micros,
                is_error: llm.error_message.is_some(),
            },
            CassettePayload::ToolSideEffect(tool) => TrajectoryStep {
                index: idx,
                action_key: format!("tool:{}", tool.tool_name),
                payload_fingerprint: tool.request_fingerprint.clone(),
                arguments_json: serde_json::from_str(&tool.canonical_arguments_json).ok(),
                output_text: tool.output_payload.clone(),
                input_tokens: 0,
                output_tokens: 0,
                duration_micros: tool.duration_micros,
                is_error: tool.is_error,
            },
            CassettePayload::StateCheckpoint(cp) => TrajectoryStep {
                index: idx,
                action_key: match &cp.handed_off_to {
                    Some(target) => format!("handoff:{target}"),
                    None => format!("checkpoint:{}", cp.label),
                },
                payload_fingerprint: cp.state_hash.clone(),
                arguments_json: serde_json::from_str(&cp.canonical_state_json).ok(),
                output_text: cp.canonical_state_json.clone(),
                input_tokens: 0,
                output_tokens: 0,
                duration_micros: 0,
                is_error: false,
            },
        })
        .collect()
}

/// Project an `AssembledTrace` pre-order traversal into normalized `TrajectoryStep` items.
pub fn steps_from_assembled_trace(trace: &AssembledTrace) -> Vec<TrajectoryStep> {
    fn visit(node: &AssembledSpanNode, out: &mut Vec<TrajectoryStep>) {
        let idx = out.len();
        let summary = node.span.extract_genai_summary();
        let action_key = if let Some(ref tool) = summary.tool_name {
            format!("tool:{tool}")
        } else if let Some(ref to) = summary.handoff_to {
            format!("handoff:{to}")
        } else if let Some(ref model) = summary.model {
            format!("llm:{}", model.to_ascii_lowercase())
        } else {
            format!("span:{}", node.span.name)
        };
        let args = node
            .span
            .attributes
            .get("gen_ai.tool.arguments")
            .and_then(|v| v.as_str())
            .and_then(|s| serde_json::from_str::<Value>(s).ok());
        let output_text = node
            .span
            .attributes
            .get("gen_ai.tool.result")
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_owned();

        out.push(TrajectoryStep {
            index: idx,
            action_key: action_key.clone(),
            payload_fingerprint: format!("{}:{output_text}", action_key),
            arguments_json: args,
            output_text,
            input_tokens: summary.usage.input_tokens,
            output_tokens: summary.usage.output_tokens,
            duration_micros: node.span.duration_ns() / 1_000,
            is_error: node.span.status.is_error(),
        });

        for child in &node.children {
            visit(child, out);
        }
    }

    let mut steps = Vec::new();
    for root in &trace.roots {
        visit(root, &mut steps);
    }
    steps
}

/// Step-by-step LCS Trajectory Diff Analyzer.
#[derive(Debug, Default, Clone, Copy)]
pub struct TrajectoryDiffAnalyzer;

impl TrajectoryDiffAnalyzer {
    pub fn compare_cassettes(baseline: &VcrCassette, candidate: &VcrCassette) -> TrajectoryDiffReport {
        let base_steps = steps_from_cassette(baseline);
        let cand_steps = steps_from_cassette(candidate);
        Self::compare_steps(&base_steps, &cand_steps)
    }

    pub fn compare_traces(
        baseline: &AssembledTrace,
        candidate: &AssembledTrace,
    ) -> TrajectoryDiffReport {
        let base_steps = steps_from_assembled_trace(baseline);
        let cand_steps = steps_from_assembled_trace(candidate);
        Self::compare_steps(&base_steps, &cand_steps)
    }

    pub fn compare_steps(
        baseline: &[TrajectoryStep],
        candidate: &[TrajectoryStep],
    ) -> TrajectoryDiffReport {
        let n = baseline.len();
        let m = candidate.len();

        // LCS DP table aligning steps on `action_key`
        let mut dp = vec![vec![0usize; m + 1]; n + 1];
        for i in (0..n).rev() {
            for j in (0..m).rev() {
                if baseline[i].action_key == candidate[j].action_key {
                    dp[i][j] = 1 + dp[i + 1][j + 1];
                } else {
                    dp[i][j] = dp[i + 1][j].max(dp[i][j + 1]);
                }
            }
        }

        let lcs_len = dp[0][0];
        let mut aligned = Vec::with_capacity(n.max(m));
        let (mut i, mut j) = (0usize, 0usize);
        let mut exact_matches = 0usize;
        let mut modified_steps = 0usize;
        let mut inserted_steps = 0usize;
        let mut removed_steps = 0usize;
        let mut first_divergence: Option<usize> = None;
        let mut sim_sum = 0.0f64;
        let mut sim_count = 0usize;

        while i < n && j < m {
            if baseline[i].action_key == candidate[j].action_key {
                let b = &baseline[i];
                let c = &candidate[j];
                let out_sim = trigram_similarity(&b.output_text, &c.output_text);
                sim_sum += out_sim;
                sim_count += 1;

                let arg_diffs = match (&b.arguments_json, &c.arguments_json) {
                    (Some(va), Some(vb)) => diff_json_values(va, vb),
                    _ => Vec::new(),
                };
                let is_exact = b.payload_fingerprint == c.payload_fingerprint
                    && b.output_text == c.output_text
                    && b.is_error == c.is_error;

                let kind = if is_exact {
                    exact_matches += 1;
                    StepAlignmentKind::ExactMatch
                } else {
                    modified_steps += 1;
                    if first_divergence.is_none() {
                        first_divergence = Some(aligned.len());
                    }
                    StepAlignmentKind::ModifiedStep
                };

                aligned.push(AlignedStepDiff {
                    kind,
                    baseline_index: Some(i),
                    candidate_index: Some(j),
                    action_key: b.action_key.clone(),
                    output_similarity: out_sim,
                    argument_mutations: arg_diffs,
                    token_delta: (c.total_tokens() as i64) - (b.total_tokens() as i64),
                    duration_delta_micros: (c.duration_micros as i64) - (b.duration_micros as i64),
                    error_transition: if b.is_error != c.is_error {
                        Some((b.is_error, c.is_error))
                    } else {
                        None
                    },
                });
                i += 1;
                j += 1;
            } else if dp[i + 1][j] >= dp[i][j + 1] {
                if first_divergence.is_none() {
                    first_divergence = Some(aligned.len());
                }
                removed_steps += 1;
                let b = &baseline[i];
                aligned.push(AlignedStepDiff {
                    kind: StepAlignmentKind::RemovedFromBaseline,
                    baseline_index: Some(i),
                    candidate_index: None,
                    action_key: b.action_key.clone(),
                    output_similarity: 0.0,
                    argument_mutations: Vec::new(),
                    token_delta: -(b.total_tokens() as i64),
                    duration_delta_micros: -(b.duration_micros as i64),
                    error_transition: None,
                });
                i += 1;
            } else {
                if first_divergence.is_none() {
                    first_divergence = Some(aligned.len());
                }
                inserted_steps += 1;
                let c = &candidate[j];
                aligned.push(AlignedStepDiff {
                    kind: StepAlignmentKind::InsertedInCandidate,
                    baseline_index: None,
                    candidate_index: Some(j),
                    action_key: c.action_key.clone(),
                    output_similarity: 0.0,
                    argument_mutations: Vec::new(),
                    token_delta: c.total_tokens() as i64,
                    duration_delta_micros: c.duration_micros as i64,
                    error_transition: None,
                });
                j += 1;
            }
        }

        while i < n {
            if first_divergence.is_none() {
                first_divergence = Some(aligned.len());
            }
            removed_steps += 1;
            let b = &baseline[i];
            aligned.push(AlignedStepDiff {
                kind: StepAlignmentKind::RemovedFromBaseline,
                baseline_index: Some(i),
                candidate_index: None,
                action_key: b.action_key.clone(),
                output_similarity: 0.0,
                argument_mutations: Vec::new(),
                token_delta: -(b.total_tokens() as i64),
                duration_delta_micros: -(b.duration_micros as i64),
                error_transition: None,
            });
            i += 1;
        }

        while j < m {
            if first_divergence.is_none() {
                first_divergence = Some(aligned.len());
            }
            inserted_steps += 1;
            let c = &candidate[j];
            aligned.push(AlignedStepDiff {
                kind: StepAlignmentKind::InsertedInCandidate,
                baseline_index: None,
                candidate_index: Some(j),
                action_key: c.action_key.clone(),
                output_similarity: 0.0,
                argument_mutations: Vec::new(),
                token_delta: c.total_tokens() as i64,
                duration_delta_micros: c.duration_micros as i64,
                error_transition: None,
            });
            j += 1;
        }

        let seq_sim = if n == 0 && m == 0 {
            1.0
        } else {
            (2.0 * (lcs_len as f64)) / ((n + m) as f64)
        };
        let mean_out_sim = if sim_count == 0 {
            if n == 0 && m == 0 { 1.0 } else { 0.0 }
        } else {
            sim_sum / (sim_count as f64)
        };

        let base_tok: u64 = baseline.iter().map(TrajectoryStep::total_tokens).sum();
        let cand_tok: u64 = candidate.iter().map(TrajectoryStep::total_tokens).sum();
        let base_dur: u64 = baseline.iter().map(|s| s.duration_micros).sum();
        let cand_dur: u64 = candidate.iter().map(|s| s.duration_micros).sum();
        let base_err = baseline.iter().filter(|s| s.is_error).count();
        let cand_err = candidate.iter().filter(|s| s.is_error).count();

        TrajectoryDiffReport {
            baseline_steps: n,
            candidate_steps: m,
            exact_matches,
            modified_steps,
            inserted_steps,
            removed_steps,
            sequence_similarity: seq_sim,
            mean_output_similarity: mean_out_sim,
            first_divergence_step: first_divergence,
            baseline_total_tokens: base_tok,
            candidate_total_tokens: cand_tok,
            net_token_delta: (cand_tok as i64) - (base_tok as i64),
            baseline_total_duration_micros: base_dur,
            candidate_total_duration_micros: cand_dur,
            net_duration_delta_micros: (cand_dur as i64) - (base_dur as i64),
            baseline_errors: base_err,
            candidate_errors: cand_err,
            aligned_steps: aligned,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::ids::TraceId;
    use crate::observability::vcr_cassette::RecordedToolSideEffect;
    use serde_json::json;

    #[test]
    fn lcs_trajectory_diff_identifies_inserted_retry_and_modified_tool_args() {
        let mut run_a = VcrCassette::new("a", TraceId::from_u128(1), 1, 100);
        run_a.append_entry(
            110,
            None,
            CassettePayload::ToolSideEffect(RecordedToolSideEffect::new(
                "search",
                None,
                &json!({"q": "rust otel"}),
                "found 10 results for rust otel",
                0,
                false,
                100,
            )),
        );
        run_a.append_entry(
            120,
            None,
            CassettePayload::ToolSideEffect(RecordedToolSideEffect::new(
                "write_report",
                None,
                &json!({"fmt": "md"}),
                "report done",
                0,
                false,
                50,
            )),
        );

        let mut run_b = VcrCassette::new("b", TraceId::from_u128(2), 1, 100);
        run_b.append_entry(
            110,
            None,
            CassettePayload::ToolSideEffect(RecordedToolSideEffect::new(
                "search",
                None,
                &json!({"q": "rust opentelemetry genai"}),
                "found 12 results for rust opentelemetry",
                0,
                false,
                140,
            )),
        );
        // Extra verification tool call inserted in candidate run_b
        run_b.append_entry(
            115,
            None,
            CassettePayload::ToolSideEffect(RecordedToolSideEffect::new(
                "verify_links",
                None,
                &json!({}),
                "links ok",
                0,
                false,
                30,
            )),
        );
        run_b.append_entry(
            125,
            None,
            CassettePayload::ToolSideEffect(RecordedToolSideEffect::new(
                "write_report",
                None,
                &json!({"fmt": "md"}),
                "report done",
                0,
                false,
                50,
            )),
        );

        let diff = TrajectoryDiffAnalyzer::compare_cassettes(&run_a, &run_b);
        assert_eq!(diff.exact_matches, 1); // write_report
        assert_eq!(diff.modified_steps, 1); // search
        assert_eq!(diff.inserted_steps, 1); // verify_links
        assert_eq!(diff.removed_steps, 0);
        assert!(diff.sequence_similarity > 0.75);
    }
}
