//! Tree-Structured Session Branch Forker, Exploration Summarizer & Divergent Branch Differ.
//!
//! Allows an autonomous coding agent to fork isolated child exploration branches (e.g., chasing
//! a flaky test hypothesis or evaluating two competing refactoring strategies) without polluting
//! the parent branch's KV-cache prefix, then fold the entire child branch back into the parent
//! as a single crisp [`BranchFoldOutcome`] + [`ArchivePointer`].

use std::collections::{BTreeMap, BTreeSet};

use serde::{Deserialize, Serialize};

use crate::context_engine::tokenizer::CalibratedTokenizer;
use crate::context_engine::types::{ContentPart, ContextMessage, ContextRole, ProviderFamily};
use crate::context_engine::{ContextEngineError, Result};

use super::archive_vault::{ArchivePointer, ArchiveVault};
use super::state_extractor::{SessionStateExtractor, StructuredSessionState};
use super::tool_integrity::ToolIntegrityEnforcer;

/// Final resolution status of an exploratory child branch when folded back into its parent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BranchResolution {
    HypothesisConfirmed,
    HypothesisRefutedDeadEnd,
    ImplementedAndVerified,
    AbortedBudgetOrTimeout,
}

/// Snapshot and live delta transcript of a forked conversation branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ConversationBranch {
    pub branch_id: String,
    pub parent_branch_id: Option<String>,
    pub label: String,
    pub hypothesis: String,
    pub fork_base_message_count: usize,
    pub fork_base_turn: usize,
    pub base_state_snapshot: StructuredSessionState,
    /// Delta messages appended purely on this branch after the fork point.
    pub delta_messages: Vec<ContextMessage>,
    pub folded: bool,
}

/// Result of collapsing a completed child branch back into its parent branch.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BranchFoldOutcome {
    pub child_branch_id: String,
    pub parent_branch_id: String,
    pub resolution: BranchResolution,
    pub archive_pointer: ArchivePointer,
    pub delta_turns_collapsed: usize,
    pub delta_tokens_collapsed: usize,
    pub mutated_files_in_branch: Vec<String>,
    pub folded_message: ContextMessage,
}

/// Conflict & divergence report comparing two sibling exploration branches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchConflictReport {
    pub branch_a_id: String,
    pub branch_b_id: String,
    pub overlapping_mutated_files: Vec<String>,
    pub unique_files_in_a: Vec<String>,
    pub unique_files_in_b: Vec<String>,
    pub branch_a_unresolved_errors: usize,
    pub branch_b_unresolved_errors: usize,
}

impl BranchConflictReport {
    /// Returns true if both branches mutated at least one identical file path.
    pub fn has_file_write_conflicts(&self) -> bool {
        !self.overlapping_mutated_files.is_empty()
    }
}

/// Manages a tree of conversation branches starting from `"main"`.
#[derive(Debug, Clone)]
pub struct SessionBranchManager {
    branches: BTreeMap<String, ConversationBranch>,
    extractor: SessionStateExtractor,
    integrity: ToolIntegrityEnforcer,
    next_seq: u64,
}

impl Default for SessionBranchManager {
    fn default() -> Self {
        Self::new_with_root("main", Vec::new(), StructuredSessionState::default())
    }
}

impl SessionBranchManager {
    /// Initializes a branch tree rooted at `root_branch_id`.
    pub fn new_with_root(
        root_branch_id: impl Into<String>,
        initial_messages: Vec<ContextMessage>,
        initial_state: StructuredSessionState,
    ) -> Self {
        let root_id = root_branch_id.into();
        let mut branches = BTreeMap::new();
        branches.insert(
            root_id.clone(),
            ConversationBranch {
                branch_id: root_id,
                parent_branch_id: None,
                label: "root".to_owned(),
                hypothesis: "primary session execution trunk".to_owned(),
                fork_base_message_count: 0,
                fork_base_turn: 0,
                base_state_snapshot: initial_state,
                delta_messages: initial_messages,
                folded: false,
            },
        );
        Self {
            branches,
            extractor: SessionStateExtractor::new(),
            integrity: ToolIntegrityEnforcer::new(),
            next_seq: 1,
        }
    }

    /// Number of branches tracked in the tree.
    pub fn branch_count(&self) -> usize {
        self.branches.len()
    }

    /// Borrows a branch by ID.
    pub fn get_branch(&self, branch_id: &str) -> Option<&ConversationBranch> {
        self.branches.get(branch_id)
    }

    /// Appends a turn message onto `branch_id`.
    pub fn append_message(&mut self, branch_id: &str, message: ContextMessage) -> Result<()> {
        let branch = self.branches.get_mut(branch_id).ok_or_else(|| {
            ContextEngineError::IntegrityViolation {
                details: format!("unknown session branch `{branch_id}`"),
            }
        })?;
        if branch.folded {
            return Err(ContextEngineError::IntegrityViolation {
                details: format!("cannot append to already-folded branch `{branch_id}`"),
            });
        }
        branch.delta_messages.push(message);
        Ok(())
    }

    /// Materializes the full effective message sequence for `branch_id` from root through ancestor forks.
    pub fn materialize_full_transcript(&self, branch_id: &str) -> Result<Vec<ContextMessage>> {
        let mut lineage = Vec::new();
        let mut cursor = Some(branch_id);
        let mut depth_guard = 0_usize;

        while let Some(cid) = cursor {
            depth_guard += 1;
            if depth_guard > 64 {
                return Err(ContextEngineError::IntegrityViolation {
                    details: "cycle detected in session branch lineage".to_owned(),
                });
            }
            let b = self.branches.get(cid).ok_or_else(|| {
                ContextEngineError::IntegrityViolation {
                    details: format!("broken ancestor branch reference `{cid}`"),
                }
            })?;
            lineage.push(b);
            cursor = b.parent_branch_id.as_deref();
        }
        lineage.reverse();

        let mut full = Vec::new();
        for (idx, b) in lineage.iter().enumerate() {
            if idx > 0 {
                full.truncate(b.fork_base_message_count.min(full.len()));
            }
            full.extend(b.delta_messages.clone());
        }
        Ok(full)
    }

    /// Forks a new isolated child exploration branch off the current tip of `parent_branch_id`.
    pub fn fork_branch(
        &mut self,
        parent_branch_id: &str,
        label: impl Into<String>,
        hypothesis: impl Into<String>,
    ) -> Result<String> {
        let parent_transcript = self.materialize_full_transcript(parent_branch_id)?;
        let parent_state = self.extractor.extract(None, &parent_transcript);
        let fork_base_turn = parent_transcript
            .iter()
            .map(|m| m.turn_index)
            .max()
            .unwrap_or(0);

        let clean_label: String = label
            .into()
            .chars()
            .map(|c| if c.is_ascii_alphanumeric() || c == '-' { c } else { '_' })
            .collect();
        let child_id = format!("br_{}_{}", self.next_seq, clean_label);
        self.next_seq += 1;

        self.branches.insert(
            child_id.clone(),
            ConversationBranch {
                branch_id: child_id.clone(),
                parent_branch_id: Some(parent_branch_id.to_owned()),
                label: clean_label,
                hypothesis: hypothesis.into(),
                fork_base_message_count: parent_transcript.len(),
                fork_base_turn,
                base_state_snapshot: parent_state,
                delta_messages: Vec::new(),
                folded: false,
            },
        );
        Ok(child_id)
    }

    /// Archives `child_branch_id`'s entire delta exploration into `vault`, generates a structured
    /// `<branch_fold_summary>` message, appends it onto the parent branch, and marks the child folded.
    #[allow(clippy::too_many_arguments)]
    pub fn fold_branch_into_parent(
        &mut self,
        child_branch_id: &str,
        resolution: BranchResolution,
        conclusion_note: &str,
        vault: &mut ArchiveVault,
        tokenizer: &CalibratedTokenizer,
        provider: ProviderFamily,
        model_id: &str,
        now_unix_ms: u64,
    ) -> Result<BranchFoldOutcome> {
        let child = self
            .branches
            .get(child_branch_id)
            .cloned()
            .ok_or_else(|| ContextEngineError::IntegrityViolation {
                details: format!("unknown child branch `{child_branch_id}`"),
            })?;
        if child.folded {
            return Err(ContextEngineError::IntegrityViolation {
                details: format!("branch `{child_branch_id}` was already folded"),
            });
        }
        let parent_id = child.parent_branch_id.clone().ok_or_else(|| {
            ContextEngineError::IntegrityViolation {
                details: "cannot fold the root trunk branch".to_owned(),
            }
        })?;
        if child.delta_messages.is_empty() {
            return Err(ContextEngineError::IntegrityViolation {
                details: format!("cannot fold empty exploration branch `{child_branch_id}`"),
            });
        }

        let (healed_delta, _) = self.integrity.repair(&child.delta_messages);
        let delta_tokens: usize = healed_delta
            .iter()
            .map(|m| tokenizer.estimate_message(provider, model_id, m).calibrated_tokens)
            .sum();
        let delta_state = self.extractor.extract(None, &healed_delta);
        let mutated_files = delta_state.mutated_file_paths();

        let archive_summary = format!(
            "Folded branch `{}` ({:?}): {}",
            child.label, resolution, child.hypothesis
        );
        let pointer =
            vault.archive_span(&healed_delta, delta_tokens, &archive_summary, now_unix_ms)?;

        let mut summary_xml = String::with_capacity(1536);
        summary_xml.push_str(&format!(
            "<branch_fold_summary branch_id=\"{}\" label=\"{}\" resolution=\"{:?}\" archive_id=\"{}\">\n",
            child.branch_id, child.label, resolution, pointer.archive_id
        ));
        summary_xml.push_str(&format!("  <hypothesis>{}</hypothesis>\n", child.hypothesis));
        summary_xml.push_str(&format!("  <conclusion>{conclusion_note}</conclusion>\n"));
        if !mutated_files.is_empty() {
            summary_xml.push_str(&format!(
                "  <branch_mutated_files>{}</branch_mutated_files>\n",
                mutated_files.join(", ")
            ));
        }
        if !delta_state.key_decisions.is_empty() {
            summary_xml.push_str("  <branch_decisions>\n");
            for d in &delta_state.key_decisions {
                summary_xml.push_str(&format!("    - {}\n", d.summary));
            }
            summary_xml.push_str("  </branch_decisions>\n");
        }
        if !delta_state.unresolved_errors.is_empty() {
            summary_xml.push_str("  <branch_unresolved_errors>\n");
            for e in &delta_state.unresolved_errors {
                summary_xml.push_str(&format!("    - {}\n", e.diagnostic));
            }
            summary_xml.push_str("  </branch_unresolved_errors>\n");
        }
        summary_xml.push_str("  ");
        summary_xml.push_str(&pointer.render_inline_tag());
        summary_xml.push_str("\n</branch_fold_summary>");

        let fold_turn = pointer.end_turn.max(child.fork_base_turn);
        let folded_message = ContextMessage {
            message_id: format!("msg_branch_fold_{}", child.branch_id),
            turn_index: fold_turn,
            role: ContextRole::User,
            parts: vec![
                pointer.to_content_part(),
                ContentPart::Text { text: summary_xml },
            ],
            pinned: false,
            relevance_score: 0.78,
            created_unix_ms: now_unix_ms,
            cache_control: None,
            metadata: BTreeMap::new(),
        };

        if let Some(c_mut) = self.branches.get_mut(child_branch_id) {
            c_mut.folded = true;
        }
        let parent_mut = self.branches.get_mut(&parent_id).ok_or_else(|| {
            ContextEngineError::IntegrityViolation {
                details: format!("parent branch `{parent_id}` missing during fold"),
            }
        })?;
        parent_mut.delta_messages.push(folded_message.clone());

        Ok(BranchFoldOutcome {
            child_branch_id: child.branch_id,
            parent_branch_id: parent_id,
            resolution,
            archive_pointer: pointer,
            delta_turns_collapsed: healed_delta.len(),
            delta_tokens_collapsed: delta_tokens,
            mutated_files_in_branch: mutated_files,
            folded_message,
        })
    }

    /// Compares two branches to identify conflicting file writes and comparative error states.
    pub fn diff_branches(&self, branch_a_id: &str, branch_b_id: &str) -> Result<BranchConflictReport> {
        let b_a = self.branches.get(branch_a_id).ok_or_else(|| {
            ContextEngineError::IntegrityViolation {
                details: format!("unknown branch `{branch_a_id}`"),
            }
        })?;
        let b_b = self.branches.get(branch_b_id).ok_or_else(|| {
            ContextEngineError::IntegrityViolation {
                details: format!("unknown branch `{branch_b_id}`"),
            }
        })?;

        let state_a = self.extractor.extract(None, &b_a.delta_messages);
        let state_b = self.extractor.extract(None, &b_b.delta_messages);

        let set_a: BTreeSet<String> = state_a.mutated_file_paths().into_iter().collect();
        let set_b: BTreeSet<String> = state_b.mutated_file_paths().into_iter().collect();

        let overlapping_mutated_files = set_a.intersection(&set_b).cloned().collect();
        let unique_files_in_a = set_a.difference(&set_b).cloned().collect();
        let unique_files_in_b = set_b.difference(&set_a).cloned().collect();

        Ok(BranchConflictReport {
            branch_a_id: branch_a_id.to_owned(),
            branch_b_id: branch_b_id.to_owned(),
            overlapping_mutated_files,
            unique_files_in_a,
            unique_files_in_b,
            branch_a_unresolved_errors: state_a.unresolved_errors.len(),
            branch_b_unresolved_errors: state_b.unresolved_errors.len(),
        })
    }
}
