//! Deterministic VCR Cassette Replayer (`CassetteReplayer`) for LLM Streams & Tool Side-Effects.
//!
//! Replays recorded `VcrCassette` interactions deterministically without hitting external
//! LLM APIs or executing destructive filesystem/network tool calls, supporting strict
//! sequential matching, content-addressed SHA-256 hash lookup, and fuzzy model/prompt
//! matching with structured divergence diagnostics.

use std::collections::{BTreeMap, HashSet};
use std::sync::Mutex;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

use crate::observability::vcr_cassette::{
    CassetteEntry, CassettePayload, RecordedChatMessage, RecordedLlmInteraction,
    RecordedStreamChunk, RecordedToolSideEffect, VcrCassette, canonicalize_json_value,
};

/// Matching discipline enforced during VCR cassette replay.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ReplayMatchMode {
    /// Next replayed call MUST match the exact next unconsumed `sequence_no` and SHA-256 fingerprint.
    #[default]
    StrictSequential,
    /// Match any unconsumed entry in the cassette with an identical SHA-256 request fingerprint
    /// (tolerates non-deterministic `tokio::join!` parallel tool fan-out ordering!).
    ContentAddressedUnordered,
    /// Match next unconsumed entry of the same kind (`llm` with same model/message count, or `tool` with same `tool_name`),
    /// recording prompt/argument drift warnings instead of failing immediately.
    FuzzyStructural,
}

/// Pacing mode when replaying recorded streaming LLM token chunks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum StreamReplayPacing {
    /// Emit all chunks immediately with zero sleep (fastest for CI regression tests).
    #[default]
    InstantZeroLatency,
    /// Sleep proportionally to recorded inter-chunk microsecond deltas (`speedup_factor = 1` -> real-time, `10` -> 10x faster).
    ScaledRealTime { speedup_factor: u32 },
}

/// Detailed error raised when a replayed agent run diverges from the recorded `VcrCassette`.
#[derive(Debug, Clone, PartialEq, Eq, Error, Serialize, Deserialize)]
pub enum ReplayDivergenceError {
    #[error("cassette exhausted at step {step}: unexpected {call_kind} '{target}'")]
    CassetteExhausted {
        step: usize,
        call_kind: String,
        target: String,
    },
    #[error("kind mismatch at seq {sequence_no}: expected {expected_kind}, got {actual_kind}")]
    KindMismatch {
        sequence_no: u32,
        expected_kind: String,
        actual_kind: String,
    },
    #[error("fingerprint mismatch at seq {sequence_no} for '{target}': expected {expected_fp}, got {actual_fp}")]
    FingerprintMismatch {
        sequence_no: u32,
        target: String,
        expected_fp: String,
        actual_fp: String,
    },
    #[error("no unconsumed cassette entry matches {call_kind} '{target}' (fingerprint {fingerprint})")]
    NoMatchingEntry {
        call_kind: String,
        target: String,
        fingerprint: String,
    },
}

/// Drift note recorded when `ReplayMatchMode::FuzzyStructural` serves an entry whose exact payload drifted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FuzzyDriftNotice {
    pub sequence_no: u32,
    pub target: String,
    pub expected_fingerprint: String,
    pub actual_fingerprint: String,
}

#[derive(Debug)]
struct ReplayCursor {
    next_seq: usize,
    consumed_seqs: HashSet<u32>,
    drift_notices: Vec<FuzzyDriftNotice>,
}

/// Deterministic VCR Replayer serving LLM streams and tool side-effects from a `VcrCassette`.
#[derive(Debug)]
pub struct CassetteReplayer {
    cassette: VcrCassette,
    mode: ReplayMatchMode,
    pacing: StreamReplayPacing,
    by_fingerprint: BTreeMap<String, Vec<usize>>,
    cursor: Mutex<ReplayCursor>,
}

impl CassetteReplayer {
    pub fn new(
        cassette: VcrCassette,
        mode: ReplayMatchMode,
        pacing: StreamReplayPacing,
    ) -> anyhow::Result<Self> {
        cassette
            .verify_integrity()
            .map_err(|e| anyhow::anyhow!("refusing to replay corrupted cassette: {e}"))?;

        let mut by_fingerprint: BTreeMap<String, Vec<usize>> = BTreeMap::new();
        for (idx, entry) in cassette.entries.iter().enumerate() {
            by_fingerprint
                .entry(entry.payload.request_fingerprint().to_owned())
                .or_default()
                .push(idx);
        }

        Ok(Self {
            cassette,
            mode,
            pacing,
            by_fingerprint,
            cursor: Mutex::new(ReplayCursor {
                next_seq: 0,
                consumed_seqs: HashSet::new(),
                drift_notices: Vec::new(),
            }),
        })
    }

    pub fn cassette(&self) -> &VcrCassette {
        &self.cassette
    }

    pub const fn rng_seed(&self) -> u64 {
        self.cassette.rng_seed
    }

    pub fn reset(&self) {
        let mut guard = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
        guard.next_seq = 0;
        guard.consumed_seqs.clear();
        guard.drift_notices.clear();
    }

    /// Match and consume a recorded `RecordedLlmInteraction` for an outbound LLM request.
    pub fn replay_llm_call(
        &self,
        provider: &str,
        model: &str,
        messages: &[RecordedChatMessage],
        tool_schemas: &Value,
    ) -> Result<RecordedLlmInteraction, ReplayDivergenceError> {
        let fp = RecordedLlmInteraction::compute_fingerprint(
            provider,
            model,
            messages,
            tool_schemas,
        );
        let target = format!("{provider}/{model}");
        let entry = self.select_entry("llm_interaction", &target, &fp, |payload| {
            matches!(
                payload,
                CassettePayload::LlmInteraction(llm)
                    if llm.model.eq_ignore_ascii_case(model) && llm.messages.len() == messages.len()
            )
        })?;

        match entry.payload {
            CassettePayload::LlmInteraction(llm) => Ok(llm),
            other => Err(ReplayDivergenceError::KindMismatch {
                sequence_no: entry.sequence_no,
                expected_kind: "llm_interaction".to_owned(),
                actual_kind: other.kind_label().to_owned(),
            }),
        }
    }

    /// Async streaming replay delivering recorded `RecordedStreamChunk` items with optional real-time pacing.
    pub async fn replay_llm_stream(
        &self,
        provider: &str,
        model: &str,
        messages: &[RecordedChatMessage],
        tool_schemas: &Value,
    ) -> Result<(Vec<RecordedStreamChunk>, RecordedLlmInteraction), ReplayDivergenceError> {
        let interaction = self.replay_llm_call(provider, model, messages, tool_schemas)?;
        let chunks = if interaction.stream_chunks.is_empty() {
            vec![RecordedStreamChunk {
                chunk_index: 0,
                offset_micros: interaction.duration_micros,
                text_delta: interaction.assembled_output_text.clone(),
                reasoning_delta: None,
                tool_call_delta_json: None,
                finish_reason: Some(interaction.finish_reason.clone()),
            }]
        } else {
            interaction.stream_chunks.clone()
        };

        if let StreamReplayPacing::ScaledRealTime { speedup_factor } = self.pacing {
            let divisor = u64::from(speedup_factor.max(1));
            let mut prev_offset = 0u64;
            for chunk in &chunks {
                let delta_us = chunk.offset_micros.saturating_sub(prev_offset) / divisor;
                prev_offset = chunk.offset_micros;
                if delta_us > 0 {
                    tokio::time::sleep(Duration::from_micros(delta_us)).await;
                }
            }
        }

        Ok((chunks, interaction))
    }

    /// Match and consume a recorded `RecordedToolSideEffect` without executing the live tool.
    pub fn replay_tool_call(
        &self,
        tool_name: &str,
        arguments: &Value,
    ) -> Result<RecordedToolSideEffect, ReplayDivergenceError> {
        let canonical_args = canonicalize_json_value(arguments);
        let fp = crate::observability::vcr_cassette::sha256_hex(
            "aumn.vcr.tool_req.v1",
            &[tool_name, &canonical_args],
        );
        let entry = self.select_entry("tool_side_effect", tool_name, &fp, |payload| {
            matches!(
                payload,
                CassettePayload::ToolSideEffect(t) if t.tool_name == tool_name
            )
        })?;

        match entry.payload {
            CassettePayload::ToolSideEffect(effect) => Ok(effect),
            other => Err(ReplayDivergenceError::KindMismatch {
                sequence_no: entry.sequence_no,
                expected_kind: "tool_side_effect".to_owned(),
                actual_kind: other.kind_label().to_owned(),
            }),
        }
    }

    fn select_entry<F>(
        &self,
        expected_kind: &str,
        target: &str,
        fingerprint: &str,
        fuzzy_predicate: F,
    ) -> Result<CassetteEntry, ReplayDivergenceError>
    where
        F: Fn(&CassettePayload) -> bool,
    {
        let mut cursor = self.cursor.lock().unwrap_or_else(|e| e.into_inner());

        match self.mode {
            ReplayMatchMode::StrictSequential => {
                while cursor.next_seq < self.cassette.entries.len()
                    && matches!(
                        self.cassette.entries[cursor.next_seq].payload,
                        CassettePayload::StateCheckpoint(_)
                    )
                {
                    let cp_seq = self.cassette.entries[cursor.next_seq].sequence_no;
                    cursor.consumed_seqs.insert(cp_seq);
                    cursor.next_seq += 1;
                }
                if cursor.next_seq >= self.cassette.entries.len() {
                    return Err(ReplayDivergenceError::CassetteExhausted {
                        step: cursor.next_seq,
                        call_kind: expected_kind.to_owned(),
                        target: target.to_owned(),
                    });
                }
                let cand = &self.cassette.entries[cursor.next_seq];
                if cand.payload.kind_label() != expected_kind {
                    return Err(ReplayDivergenceError::KindMismatch {
                        sequence_no: cand.sequence_no,
                        expected_kind: expected_kind.to_owned(),
                        actual_kind: cand.payload.kind_label().to_owned(),
                    });
                }
                if cand.payload.request_fingerprint() != fingerprint {
                    return Err(ReplayDivergenceError::FingerprintMismatch {
                        sequence_no: cand.sequence_no,
                        target: target.to_owned(),
                        expected_fp: cand.payload.request_fingerprint().to_owned(),
                        actual_fp: fingerprint.to_owned(),
                    });
                }
                cursor.consumed_seqs.insert(cand.sequence_no);
                cursor.next_seq += 1;
                Ok(cand.clone())
            }
            ReplayMatchMode::ContentAddressedUnordered => {
                if let Some(indices) = self.by_fingerprint.get(fingerprint) {
                    for &idx in indices {
                        let cand = &self.cassette.entries[idx];
                        if cand.payload.kind_label() == expected_kind
                            && !cursor.consumed_seqs.contains(&cand.sequence_no)
                        {
                            cursor.consumed_seqs.insert(cand.sequence_no);
                            return Ok(cand.clone());
                        }
                    }
                }
                Err(ReplayDivergenceError::NoMatchingEntry {
                    call_kind: expected_kind.to_owned(),
                    target: target.to_owned(),
                    fingerprint: fingerprint.to_owned(),
                })
            }
            ReplayMatchMode::FuzzyStructural => {
                for cand in &self.cassette.entries {
                    if cursor.consumed_seqs.contains(&cand.sequence_no) {
                        continue;
                    }
                    if cand.payload.kind_label() == expected_kind
                        && (cand.payload.request_fingerprint() == fingerprint
                            || fuzzy_predicate(&cand.payload))
                    {
                        if cand.payload.request_fingerprint() != fingerprint {
                            cursor.drift_notices.push(FuzzyDriftNotice {
                                sequence_no: cand.sequence_no,
                                target: target.to_owned(),
                                expected_fingerprint: cand.payload.request_fingerprint().to_owned(),
                                actual_fingerprint: fingerprint.to_owned(),
                            });
                        }
                        cursor.consumed_seqs.insert(cand.sequence_no);
                        return Ok(cand.clone());
                    }
                }
                Err(ReplayDivergenceError::NoMatchingEntry {
                    call_kind: expected_kind.to_owned(),
                    target: target.to_owned(),
                    fingerprint: fingerprint.to_owned(),
                })
            }
        }
    }

    pub fn remaining_unconsumed_interactions(&self) -> usize {
        let cursor = self.cursor.lock().unwrap_or_else(|e| e.into_inner());
        self.cassette
            .entries
            .iter()
            .filter(|e| {
                !matches!(e.payload, CassettePayload::StateCheckpoint(_))
                    && !cursor.consumed_seqs.contains(&e.sequence_no)
            })
            .count()
    }

    pub fn drift_notices(&self) -> Vec<FuzzyDriftNotice> {
        self.cursor
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .drift_notices
            .clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observability::flight_recorder::AgentFlightRecorder;
    use crate::observability::ids::TraceId;
    use crate::observability::semconv::GenAiTokenUsage;
    use serde_json::json;
    use std::sync::Arc;

    #[tokio::test]
    async fn cassette_replayer_supports_strict_and_unordered_parallel_tool_replay() {
        let rec = Arc::new(AgentFlightRecorder::default());
        let tid = TraceId::from_u128(777);
        rec.record_tool_side_effect(
            tid,
            None,
            1_000,
            RecordedToolSideEffect::new("tool_a", None, &json!({"k": 1}), "res_a", 0, false, 100),
        );
        rec.record_tool_side_effect(
            tid,
            None,
            2_000,
            RecordedToolSideEffect::new("tool_b", None, &json!({"k": 2}), "res_b", 0, false, 120),
        );
        let mut s = rec.start_streaming_llm(
            tid,
            None,
            "openai",
            "gpt-4.1",
            vec![RecordedChatMessage::new("user", "hi")],
            json!([]),
            3_000,
        );
        s.push_text_delta("hello!", 3_500);
        s.finish(None, Vec::new(), "stop", GenAiTokenUsage::new(5, 2), None, 4_000);

        let cassette = rec.seal_trace(tid).unwrap();

        // Unordered mode lets tool_b replay BEFORE tool_a (simulating tokio::join! schedule shift)
        let replayer = CassetteReplayer::new(
            cassette,
            ReplayMatchMode::ContentAddressedUnordered,
            StreamReplayPacing::InstantZeroLatency,
        )
        .unwrap();
        let rb = replayer.replay_tool_call("tool_b", &json!({"k": 2})).unwrap();
        assert_eq!(rb.output_payload, "res_b");
        let ra = replayer.replay_tool_call("tool_a", &json!({"k": 1})).unwrap();
        assert_eq!(ra.output_payload, "res_a");

        let (chunks, llm) = replayer
            .replay_llm_stream(
                "openai",
                "gpt-4.1",
                &[RecordedChatMessage::new("user", "hi")],
                &json!([]),
            )
            .await
            .unwrap();
        assert_eq!(chunks.len(), 1);
        assert_eq!(llm.assembled_output_text, "hello!");
        assert_eq!(replayer.remaining_unconsumed_interactions(), 0);
    }
}
