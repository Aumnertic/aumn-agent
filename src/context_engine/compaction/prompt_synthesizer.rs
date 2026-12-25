//! Compaction Prompt Synthesizer, Zero-Drop Invariant Guardrail & Extractive Fallback Renderer.
//!
//! Builds structured anti-hallucination summarization prompts for LLM-assisted compaction,
//! validates returned summaries against [`StructuredSessionState`] to auto-reinject any omitted
//! user prohibitions, unresolved errors, mutated file paths, or [`ArchivePointer`] IDs, and
//! provides a deterministic zero-LLM extractive fallback renderer.

use serde::{Deserialize, Serialize};

use crate::context_engine::artifact_outline::truncate_utf8_chars;
use crate::context_engine::types::{ContentPart, ContextMessage, ContextRole};

use super::archive_vault::ArchivePointer;
use super::state_extractor::StructuredSessionState;

/// Verified compaction summary output guaranteed to contain all mandatory session invariants.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GuardedCompactionDigest {
    pub final_markdown_xml: String,
    pub auto_injected_invariants: Vec<String>,
    pub referenced_archive_ids: Vec<String>,
    pub used_deterministic_fallback: bool,
}

/// Configuration for [`CompactionPromptBuilder`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptSynthesizerConfig {
    /// Target maximum words requested from an external summarizer model.
    pub target_max_summary_words: usize,
    /// Maximum per-message snippet characters embedded into the summarization prompt.
    pub max_chars_per_turn_in_prompt: usize,
    /// Enforce automatic re-injection of omitted constraints, errors, files, and archive IDs.
    pub enforce_zero_drop_guardrail: bool,
}

impl Default for PromptSynthesizerConfig {
    fn default() -> Self {
        Self {
            target_max_summary_words: 450,
            max_chars_per_turn_in_prompt: 420,
            enforce_zero_drop_guardrail: true,
        }
    }
}

/// Synthesizes summarization prompts, extractive digests, and invariant-checked checkpoints.
#[derive(Debug, Clone, Default)]
pub struct CompactionPromptBuilder {
    config: PromptSynthesizerConfig,
}

impl CompactionPromptBuilder {
    /// Constructs a builder with the specified configuration.
    pub const fn new(config: PromptSynthesizerConfig) -> Self {
        Self { config }
    }

    /// Renders an LLM summarization prompt covering `span_messages` archived under `pointer`.
    pub fn build_summarization_prompt(
        &self,
        state: &StructuredSessionState,
        span_messages: &[ContextMessage],
        pointer: &ArchivePointer,
    ) -> String {
        let mut prompt = String::with_capacity(4096);
        prompt.push_str(
            "You are a lossless technical session compactor for an autonomous coding agent.\n",
        );
        prompt.push_str(&format!(
            "Summarize conversation turns {}..={} (archived under `{}`) in at most {} words.\n",
            pointer.start_turn,
            pointer.end_turn,
            pointer.archive_id,
            self.config.target_max_summary_words
        ));
        prompt.push_str(
            "CRITICAL RULES:\n\
             1. NEVER omit any explicit user constraint/prohibition, unresolved error code, or modified file path.\n\
             2. Cite exact file paths, symbol names, CLI flags, and archive IDs verbatim.\n\
             3. Output valid XML sections: <episode_objective>, <completed_work>, <technical_findings>, <open_blockers>.\n\n",
        );

        prompt.push_str(&state.render_xml_ledger());
        prompt.push_str("\n\n<archived_span_transcript>\n");
        for msg in span_messages {
            let flat = msg.flattened_text();
            let clamped = truncate_utf8_chars(flat.trim(), self.config.max_chars_per_turn_in_prompt);
            prompt.push_str(&format!(
                "[turn={} role={}] {}\n",
                msg.turn_index,
                msg.role.as_str(),
                clamped
            ));
        }
        prompt.push_str("</archived_span_transcript>\n");
        prompt
    }

    /// Deterministically synthesizes a rich extractive episode digest without calling an LLM.
    pub fn synthesize_deterministic_extractive(
        &self,
        state: &StructuredSessionState,
        span_messages: &[ContextMessage],
        pointer: &ArchivePointer,
    ) -> GuardedCompactionDigest {
        let mut user_intents = Vec::new();
        let mut tool_timeline = Vec::new();
        let mut assistant_notes = Vec::new();

        for msg in span_messages {
            match msg.role {
                ContextRole::User => {
                    let first = msg
                        .flattened_text()
                        .lines()
                        .find(|l| !l.trim().is_empty())
                        .map(|l| truncate_utf8_chars(l.trim(), 140));
                    if let Some(line) = first {
                        if !user_intents.contains(&line) && user_intents.len() < 6 {
                            user_intents.push(line);
                        }
                    }
                }
                ContextRole::Assistant => {
                    for part in &msg.parts {
                        match part {
                            ContentPart::ToolUse {
                                tool_name,
                                arguments,
                                ..
                            } => {
                                let arg_preview = truncate_utf8_chars(
                                    &serde_json::to_string(arguments).unwrap_or_default(),
                                    90,
                                );
                                if tool_timeline.len() < 12 {
                                    tool_timeline.push(format!(
                                        "turn {}: `{tool_name}` ({arg_preview})",
                                        msg.turn_index
                                    ));
                                }
                            }
                            ContentPart::Text { text } => {
                                if let Some(first) =
                                    text.lines().map(str::trim).find(|l| l.len() >= 15)
                                {
                                    if assistant_notes.len() < 6 {
                                        assistant_notes.push(format!(
                                            "turn {}: {}",
                                            msg.turn_index,
                                            truncate_utf8_chars(first, 140)
                                        ));
                                    }
                                }
                            }
                            _ => {}
                        }
                    }
                }
                _ => {}
            }
        }

        let mut body = String::with_capacity(2048);
        body.push_str(&format!(
            "<compacted_episode archive_id=\"{}\" turns=\"{}..={}\" original_tokens=\"{}\">\n",
            pointer.archive_id, pointer.start_turn, pointer.end_turn, pointer.original_tokens
        ));
        if !user_intents.is_empty() {
            body.push_str("  <user_requests>\n");
            for u in &user_intents {
                body.push_str(&format!("    - {u}\n"));
            }
            body.push_str("  </user_requests>\n");
        }
        if !tool_timeline.is_empty() {
            body.push_str("  <tool_actions>\n");
            for t in &tool_timeline {
                body.push_str(&format!("    - {t}\n"));
            }
            body.push_str("  </tool_actions>\n");
        }
        if !assistant_notes.is_empty() {
            body.push_str("  <assistant_outcomes>\n");
            for n in &assistant_notes {
                body.push_str(&format!("    - {n}\n"));
            }
            body.push_str("  </assistant_outcomes>\n");
        }
        body.push_str("  ");
        body.push_str(&pointer.render_inline_tag());
        body.push_str("\n</compacted_episode>");

        let mut guarded = self.validate_and_enforce_guardrails(
            &body,
            state,
            std::slice::from_ref(pointer),
        );
        guarded.used_deterministic_fallback = true;
        guarded
    }

    /// Validates an external or extractive summary against `state` and `pointers`, deterministically
    /// appending any omitted constraints, unresolved errors, mutated file paths, or archive IDs.
    pub fn validate_and_enforce_guardrails(
        &self,
        candidate_summary: &str,
        state: &StructuredSessionState,
        pointers: &[ArchivePointer],
    ) -> GuardedCompactionDigest {
        let mut auto_injected = Vec::new();
        let mut final_doc = candidate_summary.trim().to_owned();
        let lower_doc = final_doc.to_ascii_lowercase();

        if self.config.enforce_zero_drop_guardrail {
            let mut missing_lines = Vec::new();

            for constraint in &state.user_constraints {
                let probe = truncate_utf8_chars(&constraint.constraint_text, 36)
                    .to_ascii_lowercase();
                let clean_probe = probe.trim_end_matches("…[truncated]");
                if !clean_probe.is_empty() && !lower_doc.contains(clean_probe) {
                    let entry = format!("CONSTRAINT: {}", constraint.constraint_text);
                    auto_injected.push(entry.clone());
                    missing_lines.push(entry);
                }
            }

            for err in &state.unresolved_errors {
                let probe = truncate_utf8_chars(&err.diagnostic, 32).to_ascii_lowercase();
                let clean_probe = probe.trim_end_matches("…[truncated]");
                if !clean_probe.is_empty() && !lower_doc.contains(clean_probe) {
                    let entry = format!("UNRESOLVED_ERROR(turn={}): {}", err.turn_index, err.diagnostic);
                    auto_injected.push(entry.clone());
                    missing_lines.push(entry);
                }
            }

            for path in state.mutated_file_paths() {
                if !final_doc.contains(&path) {
                    let entry = format!("MUTATED_FILE: {path}");
                    auto_injected.push(entry.clone());
                    missing_lines.push(entry);
                }
            }

            for ptr in pointers {
                if !final_doc.contains(&ptr.archive_id) {
                    auto_injected.push(format!("ARCHIVE_POINTER: {}", ptr.archive_id));
                    missing_lines.push(ptr.render_inline_tag());
                }
            }

            if !missing_lines.is_empty() {
                final_doc.push_str("\n<guarded_retained_invariants>\n");
                for item in missing_lines {
                    final_doc.push_str("  - ");
                    final_doc.push_str(&item);
                    final_doc.push('\n');
                }
                final_doc.push_str("</guarded_retained_invariants>");
            }
        }

        let referenced_archive_ids = pointers
            .iter()
            .filter(|p| final_doc.contains(&p.archive_id))
            .map(|p| p.archive_id.clone())
            .collect();

        GuardedCompactionDigest {
            final_markdown_xml: final_doc,
            auto_injected_invariants: auto_injected,
            referenced_archive_ids,
            used_deterministic_fallback: false,
        }
    }
}
