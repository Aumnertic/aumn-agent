//! Tool-Pair Structural Integrity Analyzer, Atomic Span Partitioner & Transcript Repairer.
//!
//! Guarantees that context compaction, sliding-window truncation, and branch forking NEVER
//! orphan a `ContentPart::ToolResult` from its originating `ContentPart::ToolUse` (or leave an
//! unanswered `ToolUse` mid-history), which would otherwise trigger hard 400 validation errors
//! on Anthropic, OpenAI, and Gemini APIs.

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::context_engine::types::{ContentPart, ContextMessage, ContextRole};

/// Pairing diagnosis for an individual `call_id` observed in a conversation transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolPairStatus {
    /// Exactly one `ToolUse` followed by one matching `ToolResult`.
    Matched,
    /// `ToolUse` appeared in an assistant message with no subsequent `ToolResult`.
    OrphanedToolUse,
    /// `ToolResult` appeared with no preceding `ToolUse` bearing the same `call_id`.
    OrphanedToolResult,
    /// Multiple `ToolResult` blocks referenced the same `call_id`.
    DuplicateToolResult { count: usize },
}

/// Directed edge tracking a tool call and all message indices participating in its lifecycle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallEdge {
    pub call_id: String,
    pub tool_name: Option<String>,
    pub use_message_index: Option<usize>,
    pub result_message_indices: Vec<usize>,
    pub status: ToolPairStatus,
}

/// Contiguous range `[start_msg_index..=end_msg_index]` closed under all `ToolUse <-> ToolResult` edges.
///
/// Any history slicer or compactor operating at [`AtomicMessageSpan`] granularity is mathematically
/// guaranteed never to separate a tool invocation from its result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AtomicMessageSpan {
    pub span_index: usize,
    pub start_msg_index: usize,
    pub end_msg_index: usize,
    pub start_turn: usize,
    pub end_turn: usize,
    pub call_ids: Vec<String>,
    pub has_unresolved_tool_error: bool,
    pub pinned: bool,
}

impl AtomicMessageSpan {
    /// Number of [`ContextMessage`] records enclosed in this atomic span.
    pub const fn message_count(&self) -> usize {
        self.end_msg_index - self.start_msg_index + 1
    }
}

/// Audit summary produced by [`ToolIntegrityEnforcer::analyze`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolIntegrityReport {
    pub total_messages: usize,
    pub total_tool_calls: usize,
    pub matched_pairs: usize,
    pub orphaned_uses: Vec<String>,
    pub orphaned_results: Vec<String>,
    pub duplicate_results: Vec<String>,
    pub edges: Vec<ToolCallEdge>,
}

impl ToolIntegrityReport {
    /// Returns true when every tool call and tool result in the transcript forms a valid 1-to-1 pair
    /// with `use_message_index < result_message_index`.
    pub fn is_clean(&self) -> bool {
        self.orphaned_uses.is_empty()
            && self.orphaned_results.is_empty()
            && self.duplicate_results.is_empty()
    }
}

/// Deterministic mutation applied while healing a corrupted or interrupted transcript.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "repair_kind", rename_all = "snake_case")]
pub enum TranscriptRepairAction {
    /// Inserted a synthetic error `ToolResult` immediately after an unanswered assistant `ToolUse`.
    SynthesizedInterruptedToolResult {
        call_id: String,
        tool_name: String,
        after_message_id: String,
    },
    /// Stripped a `ToolResult` part whose `call_id` had no preceding `ToolUse`.
    RemovedOrphanedToolResult {
        call_id: String,
        from_message_id: String,
    },
    /// Stripped a redundant duplicate `ToolResult` part for an already-satisfied `call_id`.
    RemovedDuplicateToolResult {
        call_id: String,
        from_message_id: String,
    },
    /// Dropped a message whose `parts` became empty after removing invalid tool blocks.
    DroppedEmptyShellMessage { message_id: String },
}

/// Enforces `ToolUse` / `ToolResult` structural invariants and builds atomic compaction spans.
#[derive(Debug, Clone, Default)]
pub struct ToolIntegrityEnforcer {
    synthesize_tombstone_text: String,
}

impl ToolIntegrityEnforcer {
    /// Creates a new integrity enforcer using the standard interrupted-tool tombstone notice.
    pub fn new() -> Self {
        Self {
            synthesize_tombstone_text:
                "[tool execution interrupted or cancelled before result was recorded]".to_owned(),
        }
    }

    /// Overrides the synthetic error payload injected for unanswered `ToolUse` blocks.
    pub fn with_tombstone_text(mut self, text: impl Into<String>) -> Self {
        self.synthesize_tombstone_text = text.into();
        self
    }

    /// Analyzes `messages` for tool-call pairing anomalies without modifying the transcript.
    pub fn analyze(&self, messages: &[ContextMessage]) -> ToolIntegrityReport {
        let mut edge_map: BTreeMap<String, (Option<String>, Option<usize>, Vec<usize>)> =
            BTreeMap::new();
        let mut order: Vec<String> = Vec::new();

        for (msg_idx, msg) in messages.iter().enumerate() {
            for part in &msg.parts {
                match part {
                    ContentPart::ToolUse {
                        call_id, tool_name, ..
                    } => {
                        let entry = edge_map.entry(call_id.clone()).or_insert_with(|| {
                            order.push(call_id.clone());
                            (Some(tool_name.clone()), None, Vec::new())
                        });
                        if entry.0.is_none() {
                            entry.0 = Some(tool_name.clone());
                        }
                        if entry.1.is_none() {
                            entry.1 = Some(msg_idx);
                        }
                    }
                    ContentPart::ToolResult {
                        call_id, tool_name, ..
                    } => {
                        let entry = edge_map.entry(call_id.clone()).or_insert_with(|| {
                            order.push(call_id.clone());
                            (tool_name.clone(), None, Vec::new())
                        });
                        if entry.0.is_none() {
                            entry.0 = tool_name.clone();
                        }
                        entry.2.push(msg_idx);
                    }
                    _ => {}
                }
            }
        }

        let mut matched_pairs = 0_usize;
        let mut orphaned_uses = Vec::new();
        let mut orphaned_results = Vec::new();
        let mut duplicate_results = Vec::new();
        let mut edges = Vec::with_capacity(order.len());

        for call_id in order {
            let Some((tool_name, use_idx, res_indices)) = edge_map.remove(&call_id) else {
                continue;
            };
            let status = match (use_idx, res_indices.as_slice()) {
                (Some(u), [r]) if u < *r => {
                    matched_pairs += 1;
                    ToolPairStatus::Matched
                }
                (Some(_), []) => {
                    orphaned_uses.push(call_id.clone());
                    ToolPairStatus::OrphanedToolUse
                }
                (None, _) => {
                    orphaned_results.push(call_id.clone());
                    ToolPairStatus::OrphanedToolResult
                }
                (Some(u), [r]) if *r <= u => {
                    orphaned_results.push(call_id.clone());
                    ToolPairStatus::OrphanedToolResult
                }
                (Some(_), many) => {
                    duplicate_results.push(call_id.clone());
                    ToolPairStatus::DuplicateToolResult { count: many.len() }
                }
            };

            edges.push(ToolCallEdge {
                call_id,
                tool_name,
                use_message_index: use_idx,
                result_message_indices: res_indices,
                status,
            });
        }

        ToolIntegrityReport {
            total_messages: messages.len(),
            total_tool_calls: edges.len(),
            matched_pairs,
            orphaned_uses,
            orphaned_results,
            duplicate_results,
            edges,
        }
    }

    /// Repairs orphaned or duplicate `ToolUse` / `ToolResult` blocks so the returned transcript
    /// satisfies strict 1-to-1 ordered pairing across all providers.
    pub fn repair(
        &self,
        messages: &[ContextMessage],
    ) -> (Vec<ContextMessage>, Vec<TranscriptRepairAction>) {
        let mut actions = Vec::new();

        // Pass 1: Collect all valid `(call_id -> (use_msg_idx, tool_name))` declarations
        // and locate which valid `ToolResult` message index satisfies each `call_id`.
        let mut declared_uses: BTreeMap<String, (usize, String)> = BTreeMap::new();
        for (idx, msg) in messages.iter().enumerate() {
            for part in &msg.parts {
                if let ContentPart::ToolUse {
                    call_id, tool_name, ..
                } = part
                {
                    declared_uses
                        .entry(call_id.clone())
                        .or_insert_with(|| (idx, tool_name.clone()));
                }
            }
        }

        // Pass 2: Filter orphaned and duplicate `ToolResult` blocks; track satisfied `call_id`s.
        let mut satisfied_calls: BTreeSet<String> = BTreeSet::new();
        let mut cleaned_pass: Vec<(usize, ContextMessage)> = Vec::with_capacity(messages.len());

        for (orig_idx, msg) in messages.iter().enumerate() {
            let mut kept_parts = Vec::with_capacity(msg.parts.len());
            for part in &msg.parts {
                if let ContentPart::ToolResult { call_id, .. } = part {
                    let Some(&(use_idx, _)) = declared_uses.get(call_id) else {
                        actions.push(TranscriptRepairAction::RemovedOrphanedToolResult {
                            call_id: call_id.clone(),
                            from_message_id: msg.message_id.clone(),
                        });
                        continue;
                    };
                    if orig_idx <= use_idx {
                        actions.push(TranscriptRepairAction::RemovedOrphanedToolResult {
                            call_id: call_id.clone(),
                            from_message_id: msg.message_id.clone(),
                        });
                        continue;
                    }
                    if !satisfied_calls.insert(call_id.clone()) {
                        actions.push(TranscriptRepairAction::RemovedDuplicateToolResult {
                            call_id: call_id.clone(),
                            from_message_id: msg.message_id.clone(),
                        });
                        continue;
                    }
                }
                kept_parts.push(part.clone());
            }

            if kept_parts.is_empty() {
                actions.push(TranscriptRepairAction::DroppedEmptyShellMessage {
                    message_id: msg.message_id.clone(),
                });
            } else {
                let mut cloned = msg.clone();
                cloned.parts = kept_parts;
                cleaned_pass.push((orig_idx, cloned));
            }
        }

        // Pass 3: Inject synthetic interrupted `ToolResult` messages immediately after any assistant
        // message containing unanswered `ToolUse` calls.
        let mut healed = Vec::with_capacity(cleaned_pass.len() + 2);
        for (_orig_idx, msg) in cleaned_pass {
            let mut missing_for_msg: Vec<(String, String)> = Vec::new();
            for part in &msg.parts {
                if let ContentPart::ToolUse {
                    call_id, tool_name, ..
                } = part
                {
                    if !satisfied_calls.contains(call_id) {
                        satisfied_calls.insert(call_id.clone());
                        missing_for_msg.push((call_id.clone(), tool_name.clone()));
                    }
                }
            }

            let turn_idx = msg.turn_index;
            let after_id = msg.message_id.clone();
            healed.push(msg);

            for (call_id, tool_name) in missing_for_msg {
                actions.push(TranscriptRepairAction::SynthesizedInterruptedToolResult {
                    call_id: call_id.clone(),
                    tool_name: tool_name.clone(),
                    after_message_id: after_id.clone(),
                });
                let synthetic = ContextMessage {
                    message_id: format!("msg_repaired_tr_{turn_idx}_{call_id}"),
                    turn_index: turn_idx,
                    role: ContextRole::Tool,
                    parts: vec![ContentPart::ToolResult {
                        call_id,
                        tool_name: Some(tool_name),
                        content: self.synthesize_tombstone_text.clone(),
                        is_error: true,
                        offloaded: None,
                    }],
                    pinned: false,
                    relevance_score: 0.6,
                    created_unix_ms: 0,
                    cache_control: None,
                    metadata: BTreeMap::new(),
                };
                healed.push(synthetic);
            }
        }

        (healed, actions)
    }

    /// Partitions `messages` into minimal contiguous [`AtomicMessageSpan`] blocks such that no
    /// `ToolUse <-> ToolResult` interval crosses a span boundary.
    pub fn partition_atomic_spans(&self, messages: &[ContextMessage]) -> Vec<AtomicMessageSpan> {
        if messages.is_empty() {
            return Vec::new();
        }

        // Map every `call_id` to `(min_msg_idx, max_msg_idx)` across all references.
        let mut call_bounds: BTreeMap<String, (usize, usize)> = BTreeMap::new();
        for (idx, msg) in messages.iter().enumerate() {
            for cid in msg
                .tool_use_call_ids()
                .into_iter()
                .chain(msg.tool_result_call_ids())
            {
                call_bounds
                    .entry(cid.to_owned())
                    .and_modify(|b| {
                        b.0 = b.0.min(idx);
                        b.1 = b.1.max(idx);
                    })
                    .or_insert((idx, idx));
            }
        }

        // For each message index `i`, compute the farthest right index `reach[i]` required to close
        // any tool call touched at `i`.
        let mut reach: Vec<usize> = (0..messages.len()).collect();
        for &(lo, hi) in call_bounds.values() {
            reach[lo] = reach[lo].max(hi);
        }

        // Sweep-line interval merging `[span_start..=cur_max_reach]`.
        let mut spans = Vec::new();
        let mut idx = 0_usize;
        while idx < messages.len() {
            let start = idx;
            let mut max_end = reach[idx];
            let mut cursor = idx;
            while cursor <= max_end && cursor < messages.len() {
                max_end = max_end.max(reach[cursor]);
                cursor += 1;
            }
            let end = max_end.min(messages.len() - 1);

            let mut call_ids = Vec::new();
            let mut has_err = false;
            let mut pinned = false;
            let mut start_turn = messages[start].turn_index;
            let mut end_turn = messages[start].turn_index;

            for msg in &messages[start..=end] {
                start_turn = start_turn.min(msg.turn_index);
                end_turn = end_turn.max(msg.turn_index);
                pinned |= msg.pinned;
                for part in &msg.parts {
                    match part {
                        ContentPart::ToolUse { call_id, .. } => {
                            if !call_ids.contains(call_id) {
                                call_ids.push(call_id.clone());
                            }
                        }
                        ContentPart::ToolResult {
                            call_id, is_error, ..
                        } => {
                            if !call_ids.contains(call_id) {
                                call_ids.push(call_id.clone());
                            }
                            has_err |= *is_error;
                        }
                        _ => {}
                    }
                }
            }

            spans.push(AtomicMessageSpan {
                span_index: spans.len(),
                start_msg_index: start,
                end_msg_index: end,
                start_turn,
                end_turn,
                call_ids,
                has_unresolved_tool_error: has_err,
                pinned,
            });
            idx = end + 1;
        }

        spans
    }
}
