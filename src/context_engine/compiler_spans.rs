//! Atomic Turn Span Grouping & Multi-Resolution Resource Rendering Helpers for Compiler Packing.

use std::collections::BTreeSet;

use super::artifact_outline::truncate_utf8_chars;
use super::knapsack::VariantResolution;
use super::types::{ContentPart, ContextMessage, ContextRole, PinnedResource};

/// Wire serialization target associated with a compiled segment index so cache-control
/// directives propagate accurately onto system blocks, tool arrays, or turn messages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SegmentWireTarget {
    SystemBlock(usize),
    ToolBlock,
    MessageIndex(usize),
}

/// Multi-resolution rendered bodies (`Full`, `CompactPreview`, `PointerStub`) for a [`PinnedResource`].
#[derive(Debug, Clone)]
pub(crate) struct ResourceVariants {
    pub resource: PinnedResource,
    pub full_body: String,
    pub preview_body: Option<String>,
    pub stub_body: String,
}

impl ResourceVariants {
    /// Selects the concrete rendered markdown text corresponding to `res`.
    pub fn render(&self, res: VariantResolution) -> String {
        match res {
            VariantResolution::Full => self.full_body.clone(),
            VariantResolution::CompactPreview => self
                .preview_body
                .clone()
                .unwrap_or_else(|| self.full_body.clone()),
            VariantResolution::PointerStub => self.stub_body.clone(),
        }
    }
}

/// Indivisible conversation turn group keeping assistant `ToolUse` calls bound to their `ToolResult`s.
#[derive(Debug, Clone)]
pub(crate) struct AtomicTurnSpan {
    pub span_id: String,
    pub start_turn: usize,
    pub end_turn: usize,
    pub contains_tool_pair: bool,
    pub messages: Vec<ContextMessage>,
}

/// Groups consecutive messages so every assistant `tool_use` stays inseparably bound
/// to its matching `tool_result` messages during knapsack allocation.
pub(crate) fn group_into_atomic_turn_spans(messages: &[ContextMessage]) -> Vec<AtomicTurnSpan> {
    let mut spans = Vec::new();
    let mut idx = 0_usize;

    while idx < messages.len() {
        let first = &messages[idx];
        let mut pending_calls: BTreeSet<String> = first
            .tool_use_call_ids()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let has_tools = !pending_calls.is_empty();
        let mut group_msgs = vec![first.clone()];
        let start_turn = first.turn_index;
        let mut end_turn = first.turn_index;
        idx += 1;

        while !pending_calls.is_empty() && idx < messages.len() {
            let next_msg = &messages[idx];
            let result_ids = next_msg.tool_result_call_ids();
            if result_ids.is_empty() && next_msg.role != ContextRole::Tool {
                break;
            }
            for cid in result_ids {
                pending_calls.remove(cid);
            }
            for new_use in next_msg.tool_use_call_ids() {
                pending_calls.insert(new_use.to_owned());
            }
            end_turn = end_turn.max(next_msg.turn_index);
            group_msgs.push(next_msg.clone());
            idx += 1;
        }

        spans.push(AtomicTurnSpan {
            span_id: format!("span_{}_{}", spans.len(), first.message_id),
            start_turn,
            end_turn,
            contains_tool_pair: has_tools,
            messages: group_msgs,
        });
    }
    spans
}

/// Appends any scrubbed volatile runtime notes onto the active user prompt tail.
pub(crate) fn build_active_turn_message(
    active: Option<ContextMessage>,
    volatile_note: Option<&str>,
    fallback_turn_idx: usize,
) -> Option<ContextMessage> {
    match (active, volatile_note) {
        (Some(mut msg), Some(note)) => {
            msg.parts.push(ContentPart::Text {
                text: note.to_owned(),
            });
            Some(msg)
        }
        (Some(msg), None) => Some(msg),
        (None, Some(note)) => Some(ContextMessage::plain(
            format!("msg_volatile_tail_{fallback_turn_idx}"),
            fallback_turn_idx,
            ContextRole::User,
            note.to_owned(),
        )),
        (None, None) => None,
    }
}

/// Extracts a 64-character UTF-8 safe single-line snippet for diagnostic segment inspection.
pub(crate) fn preview_snippet(text: &str) -> String {
    let first_line = text.lines().next().unwrap_or_default().trim();
    truncate_utf8_chars(first_line, 64)
}
