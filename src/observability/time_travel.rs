//! Deterministic Time-Travel Debugger & Counterfactual Timeline Forker (`TimeTravelDebugger`).
//!
//! Enables stepping forward/backward across recorded `VcrCassette` frames,
//! reconstructing cumulative conversation context, agent ownership, token spend,
//! and JSON state diffs at any historical `sequence_no`, evaluating conditional
//! breakpoints, and branching modified counterfactual `VcrCassette` forks.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::observability::ids::TraceId;
use crate::observability::semconv::GenAiTokenUsage;
use crate::observability::vcr_cassette::{
    CassetteEntry, CassettePayload, RecordedChatMessage, VcrCassette,
};

/// Declarative breakpoint predicate halting `TimeTravelDebugger::continue_to_next_breakpoint`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DebugBreakpoint {
    /// Stop at exact 0-based `sequence_no`.
    AtStep(u32),
    /// Stop whenever the specified tool is invoked.
    OnToolCall(String),
    /// Stop on any tool side-effect error or LLM error response.
    OnAnyError,
    /// Stop when active agent transitions via a state checkpoint handoff.
    OnAgentHandoff,
    /// Stop once cumulative total tokens reach or exceed `min_total_tokens`.
    OnCumulativeTokensAtLeast(u64),
    /// Stop when LLM output or tool result contains `substring`.
    OnOutputContains(String),
}

/// Reconstructed state of an agent session after replaying steps `0..=step_index`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TimeTravelFrame {
    pub step_index: usize,
    pub sequence_no: u32,
    pub timestamp_unix_nano: u64,
    pub active_agent: String,
    pub active_model: Option<String>,
    pub cumulative_usage: GenAiTokenUsage,
    pub cumulative_duration_micros: u64,
    pub error_count: usize,
    pub transcript_len: usize,
    pub last_messages: Vec<RecordedChatMessage>,
    pub current_state: Value,
    pub entry_summary: String,
    pub is_error_step: bool,
}

/// Field-level JSON mutation observed between two state checkpoints or tool steps.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StateFieldMutation {
    pub json_pointer: String,
    pub before: Option<Value>,
    pub after: Option<Value>,
}

/// Compute recursive JSON pointer diffs (`""`, `"/key"`, `"/arr/0"`) between two JSON values.
pub fn diff_json_values(before: &Value, after: &Value) -> Vec<StateFieldMutation> {
    fn walk(path: &str, a: &Value, b: &Value, out: &mut Vec<StateFieldMutation>) {
        if a == b {
            return;
        }
        match (a, b) {
            (Value::Object(ma), Value::Object(mb)) => {
                let mut keys: Vec<&String> = ma.keys().chain(mb.keys()).collect();
                keys.sort_unstable();
                keys.dedup();
                for k in keys {
                    let escaped = k.replace('~', "~0").replace('/', "~1");
                    let sub = format!("{path}/{escaped}");
                    match (ma.get(k), mb.get(k)) {
                        (Some(va), Some(vb)) => walk(&sub, va, vb, out),
                        (Some(va), None) => out.push(StateFieldMutation {
                            json_pointer: sub,
                            before: Some(va.clone()),
                            after: None,
                        }),
                        (None, Some(vb)) => out.push(StateFieldMutation {
                            json_pointer: sub,
                            before: None,
                            after: Some(vb.clone()),
                        }),
                        (None, None) => {}
                    }
                }
            }
            (Value::Array(aa), Value::Array(ab)) => {
                let max_len = aa.len().max(ab.len());
                for idx in 0..max_len {
                    let sub = format!("{path}/{idx}");
                    match (aa.get(idx), ab.get(idx)) {
                        (Some(va), Some(vb)) => walk(&sub, va, vb, out),
                        (Some(va), None) => out.push(StateFieldMutation {
                            json_pointer: sub,
                            before: Some(va.clone()),
                            after: None,
                        }),
                        (None, Some(vb)) => out.push(StateFieldMutation {
                            json_pointer: sub,
                            before: None,
                            after: Some(vb.clone()),
                        }),
                        (None, None) => {}
                    }
                }
            }
            _ => out.push(StateFieldMutation {
                json_pointer: if path.is_empty() {
                    "/".to_owned()
                } else {
                    path.to_owned()
                },
                before: Some(a.clone()),
                after: Some(b.clone()),
            }),
        }
    }

    let mut diffs = Vec::new();
    walk("", before, after, &mut diffs);
    diffs
}

/// Interactive/programmatic Time-Travel Debugger over a recorded `VcrCassette`.
#[derive(Debug, Clone)]
pub struct TimeTravelDebugger {
    cassette: VcrCassette,
    frames: Vec<TimeTravelFrame>,
    cursor: usize,
    breakpoints: BTreeMap<u32, DebugBreakpoint>,
    next_bp_id: u32,
}

impl TimeTravelDebugger {
    pub fn from_cassette(cassette: VcrCassette) -> anyhow::Result<Self> {
        cassette
            .verify_integrity()
            .map_err(|e| anyhow::anyhow!("invalid cassette integrity: {e}"))?;
        let frames = materialize_frames(&cassette);
        Ok(Self {
            cassette,
            frames,
            cursor: 0,
            breakpoints: BTreeMap::new(),
            next_bp_id: 1,
        })
    }

    pub fn total_steps(&self) -> usize {
        self.frames.len()
    }

    pub fn current_step(&self) -> usize {
        self.cursor
    }

    pub fn current_frame(&self) -> Option<&TimeTravelFrame> {
        self.frames.get(self.cursor)
    }

    pub fn current_entry(&self) -> Option<&CassetteEntry> {
        self.cassette.entries.get(self.cursor)
    }

    pub fn frame_at(&self, step: usize) -> Option<&TimeTravelFrame> {
        self.frames.get(step)
    }

    pub fn seek(&mut self, step: usize) -> Option<&TimeTravelFrame> {
        if self.frames.is_empty() {
            return None;
        }
        self.cursor = step.min(self.frames.len() - 1);
        self.frames.get(self.cursor)
    }

    pub fn step_forward(&mut self) -> Option<&TimeTravelFrame> {
        if self.cursor + 1 < self.frames.len() {
            self.cursor += 1;
            self.frames.get(self.cursor)
        } else {
            None
        }
    }

    pub fn step_backward(&mut self) -> Option<&TimeTravelFrame> {
        if self.cursor > 0 {
            self.cursor -= 1;
            self.frames.get(self.cursor)
        } else {
            None
        }
    }

    pub fn add_breakpoint(&mut self, bp: DebugBreakpoint) -> u32 {
        let id = self.next_bp_id;
        self.next_bp_id = self.next_bp_id.saturating_add(1);
        self.breakpoints.insert(id, bp);
        id
    }

    pub fn remove_breakpoint(&mut self, bp_id: u32) -> bool {
        self.breakpoints.remove(&bp_id).is_some()
    }

    /// Advance forward from `cursor + 1` until any active `DebugBreakpoint` triggers, returning `(bp_id, frame)`.
    pub fn continue_to_next_breakpoint(&mut self) -> Option<(u32, &TimeTravelFrame)> {
        if self.frames.is_empty() {
            return None;
        }
        let start = self.cursor + 1;
        for idx in start..self.frames.len() {
            let entry = &self.cassette.entries[idx];
            let frame = &self.frames[idx];
            for (&bp_id, bp) in &self.breakpoints {
                if breakpoint_matches(bp, entry, frame) {
                    self.cursor = idx;
                    return Some((bp_id, &self.frames[self.cursor]));
                }
            }
        }
        self.cursor = self.frames.len() - 1;
        None
    }

    /// Diff reconstructed JSON agent state between two steps `step_a` and `step_b`.
    pub fn diff_state_between(
        &self,
        step_a: usize,
        step_b: usize,
    ) -> Option<Vec<StateFieldMutation>> {
        let fa = self.frames.get(step_a)?;
        let fb = self.frames.get(step_b)?;
        Some(diff_json_values(&fa.current_state, &fb.current_state))
    }

    /// Fork a counterfactual `VcrCassette` truncated to `0..=fork_step` (optionally replacing `fork_step`'s payload),
    /// re-computing a clean hash-chained cassette ready for divergent replay experiments!
    pub fn fork_at(
        &self,
        fork_step: usize,
        new_cassette_id: impl Into<String>,
        new_trace_id: TraceId,
        replacement_at_fork: Option<CassettePayload>,
    ) -> Option<VcrCassette> {
        if fork_step >= self.cassette.entries.len() {
            return None;
        }
        let mut forked = VcrCassette::new(
            new_cassette_id,
            new_trace_id,
            self.cassette.rng_seed,
            self.cassette.recorded_at_unix_nano,
        );
        forked.workflow_id = self.cassette.workflow_id.clone();
        forked.git_revision = self.cassette.git_revision.clone();
        forked.tags = self.cassette.tags.clone();
        forked
            .tags
            .insert("forked_from".to_owned(), self.cassette.cassette_id.clone());
        forked
            .tags
            .insert("fork_step".to_owned(), fork_step.to_string());

        for idx in 0..=fork_step {
            let orig = &self.cassette.entries[idx];
            let payload = if idx == fork_step {
                replacement_at_fork
                    .clone()
                    .unwrap_or_else(|| orig.payload.clone())
            } else {
                orig.payload.clone()
            };
            forked.append_entry(orig.timestamp_unix_nano, orig.span_id, payload);
        }
        Some(forked)
    }
}

fn materialize_frames(cassette: &VcrCassette) -> Vec<TimeTravelFrame> {
    let mut frames = Vec::with_capacity(cassette.entries.len());
    let mut active_agent = "main_agent".to_owned();
    let mut active_model: Option<String> = None;
    let mut cumulative_usage = GenAiTokenUsage::default();
    let mut cumulative_duration_micros = 0u64;
    let mut error_count = 0usize;
    let mut transcript: Vec<RecordedChatMessage> = Vec::new();
    let mut current_state = Value::Object(serde_json::Map::new());

    for (idx, entry) in cassette.entries.iter().enumerate() {
        let mut is_err = false;
        let summary = match &entry.payload {
            CassettePayload::LlmInteraction(llm) => {
                active_model = Some(llm.model.clone());
                cumulative_usage.accumulate(&llm.usage);
                cumulative_duration_micros =
                    cumulative_duration_micros.saturating_add(llm.duration_micros);
                if !llm.messages.is_empty() {
                    transcript = llm.messages.clone();
                }
                transcript.push(RecordedChatMessage::new(
                    "assistant",
                    llm.assembled_output_text.clone(),
                ));
                if llm.error_message.is_some() {
                    is_err = true;
                    error_count += 1;
                }
                format!(
                    "LLM {} ({} in / {} out tok)",
                    llm.model, llm.usage.input_tokens, llm.usage.output_tokens
                )
            }
            CassettePayload::ToolSideEffect(tool) => {
                cumulative_duration_micros =
                    cumulative_duration_micros.saturating_add(tool.duration_micros);
                let mut msg =
                    RecordedChatMessage::new("tool", tool.output_payload.clone());
                msg.name = Some(tool.tool_name.clone());
                msg.tool_call_id = tool.tool_call_id.clone();
                transcript.push(msg);
                if tool.is_error {
                    is_err = true;
                    error_count += 1;
                }
                format!("Tool {} (exit={})", tool.tool_name, tool.exit_code)
            }
            CassettePayload::StateCheckpoint(cp) => {
                active_agent = cp
                    .handed_off_to
                    .clone()
                    .unwrap_or_else(|| cp.active_agent.clone());
                if let Ok(parsed) = serde_json::from_str::<Value>(&cp.canonical_state_json) {
                    current_state = parsed;
                }
                format!("Checkpoint '{}' (agent={active_agent})", cp.label)
            }
        };

        let tail_start = transcript.len().saturating_sub(4);
        frames.push(TimeTravelFrame {
            step_index: idx,
            sequence_no: entry.sequence_no,
            timestamp_unix_nano: entry.timestamp_unix_nano,
            active_agent: active_agent.clone(),
            active_model: active_model.clone(),
            cumulative_usage,
            cumulative_duration_micros,
            error_count,
            transcript_len: transcript.len(),
            last_messages: transcript[tail_start..].to_vec(),
            current_state: current_state.clone(),
            entry_summary: summary,
            is_error_step: is_err,
        });
    }
    frames
}

fn breakpoint_matches(
    bp: &DebugBreakpoint,
    entry: &CassetteEntry,
    frame: &TimeTravelFrame,
) -> bool {
    match bp {
        DebugBreakpoint::AtStep(s) => entry.sequence_no == *s,
        DebugBreakpoint::OnToolCall(name) => matches!(
            &entry.payload,
            CassettePayload::ToolSideEffect(t) if t.tool_name == *name
        ),
        DebugBreakpoint::OnAnyError => frame.is_error_step,
        DebugBreakpoint::OnAgentHandoff => matches!(
            &entry.payload,
            CassettePayload::StateCheckpoint(cp) if cp.handed_off_to.is_some()
        ),
        DebugBreakpoint::OnCumulativeTokensAtLeast(threshold) => {
            frame.cumulative_usage.total_tokens() >= *threshold
        }
        DebugBreakpoint::OnOutputContains(needle) => match &entry.payload {
            CassettePayload::LlmInteraction(llm) => llm.assembled_output_text.contains(needle),
            CassettePayload::ToolSideEffect(t) => t.output_payload.contains(needle),
            CassettePayload::StateCheckpoint(cp) => cp.canonical_state_json.contains(needle),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::vcr_cassette::{RecordedStateCheckpoint, RecordedToolSideEffect};
    use serde_json::json;

    #[test]
    fn time_travel_debugger_steps_hits_breakpoints_diffs_state_and_forks() {
        let mut cas = VcrCassette::new("tt-1", TraceId::from_u128(1), 7, 1_000);
        cas.append_entry(
            1_100,
            None,
            CassettePayload::StateCheckpoint(RecordedStateCheckpoint::new(
                "init",
                "main",
                None,
                &json!({"phase": "plan", "retries": 0}),
            )),
        );
        cas.append_entry(
            1_200,
            None,
            CassettePayload::ToolSideEffect(RecordedToolSideEffect::new(
                "bash",
                None,
                &json!({"cmd": "false"}),
                "permission denied",
                1,
                true,
                50,
            )),
        );
        cas.append_entry(
            1_300,
            None,
            CassettePayload::StateCheckpoint(RecordedStateCheckpoint::new(
                "retry",
                "main",
                Some("fixer".to_owned()),
                &json!({"phase": "recover", "retries": 1}),
            )),
        );

        let mut dbg = TimeTravelDebugger::from_cassette(cas).unwrap();
        let bp = dbg.add_breakpoint(DebugBreakpoint::OnAnyError);
        let (hit_id, frame) = dbg.continue_to_next_breakpoint().expect("hit error bp");
        assert_eq!(hit_id, bp);
        assert_eq!(frame.sequence_no, 1);

        let mutations = dbg.diff_state_between(0, 2).unwrap();
        assert_eq!(mutations.len(), 2);

        let forked = dbg
            .fork_at(
                1,
                "tt-forked",
                TraceId::from_u128(2),
                Some(CassettePayload::ToolSideEffect(RecordedToolSideEffect::new(
                    "bash",
                    None,
                    &json!({"cmd": "true"}),
                    "ok",
                    0,
                    false,
                    20,
                ))),
            )
            .unwrap();
        assert!(forked.verify_integrity().is_ok());
        assert_eq!(forked.entries.len(), 2);
    }
}
