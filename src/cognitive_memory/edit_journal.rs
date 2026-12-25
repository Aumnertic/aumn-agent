//! Transactional audit journal, LCS line-diff generator, revision history reconstruction,
//! and multi-block atomic batch self-edit transactions for Core Memory blocks.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::core_blocks::{CoreMemoryBank, SelfEditOutcome};
use super::types::{
    CognitiveMemoryError, MemoryBlockId, Revision, TimeWindow,
};

/// Categorizes the self-editing operation applied to a Core Memory block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum CoreEditKind {
    Append {
        appended_chars: usize,
    },
    Replace {
        removed_chars: usize,
        inserted_chars: usize,
    },
    Rethink,
    Rollback {
        restored_revision: Revision,
    },
}

impl CoreEditKind {
    pub fn op_name(&self) -> &'static str {
        match self {
            Self::Append { .. } => "append",
            Self::Replace { .. } => "replace",
            Self::Rethink => "rethink",
            Self::Rollback { .. } => "rollback",
        }
    }
}

/// Immutable audit log entry capturing a single Core Memory block mutation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CoreEditRecord {
    pub sequence: u64,
    pub block_id: MemoryBlockId,
    pub previous_revision: Revision,
    pub new_revision: Revision,
    pub kind: CoreEditKind,
    pub previous_value: String,
    pub new_value: String,
    pub unified_diff: String,
    pub rationale: Option<String>,
    pub timestamp_ms: i64,
}

/// Summary statistics across the Core Memory self-edit journal.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EditJournalStats {
    pub total_edits: usize,
    pub append_count: usize,
    pub replace_count: usize,
    pub rethink_count: usize,
    pub rollback_count: usize,
    pub distinct_blocks_edited: usize,
}

/// Ordered audit log and revision time-machine for Core Memory self-editing operations.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreEditJournal {
    next_sequence: u64,
    max_retained_records: usize,
    records: Vec<CoreEditRecord>,
    by_block: BTreeMap<MemoryBlockId, Vec<usize>>,
}

impl Default for CoreEditJournal {
    fn default() -> Self {
        Self::new(2_048)
    }
}

impl CoreEditJournal {
    pub fn new(max_retained_records: usize) -> Self {
        Self {
            next_sequence: 1,
            max_retained_records: max_retained_records.max(16),
            records: Vec::new(),
            by_block: BTreeMap::new(),
        }
    }

    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn records(&self) -> &[CoreEditRecord] {
        &self.records
    }

    /// Appends a newly committed `CoreEditRecord`, assigning its monotonic sequence ID
    /// and pruning oldest records if `max_retained_records` is exceeded.
    pub fn record_edit(&mut self, mut record: CoreEditRecord) -> u64 {
        let seq = if record.sequence == 0 {
            let assigned = self.next_sequence;
            self.next_sequence = self.next_sequence.saturating_add(1);
            assigned
        } else {
            if record.sequence >= self.next_sequence {
                self.next_sequence = record.sequence.saturating_add(1);
            }
            record.sequence
        };
        record.sequence = seq;

        if self.records.len() >= self.max_retained_records {
            let drop_count = (self.max_retained_records / 8).max(1);
            self.records.drain(0..drop_count);
            self.rebuild_index();
        }

        let idx = self.records.len();
        self.by_block
            .entry(record.block_id.clone())
            .or_default()
            .push(idx);
        self.records.push(record);
        seq
    }

    /// Restores persisted records loaded from SQLite in sequence order.
    pub fn restore_records(&mut self, mut loaded: Vec<CoreEditRecord>) {
        loaded.sort_by_key(|r| r.sequence);
        self.records.clear();
        self.by_block.clear();
        self.next_sequence = 1;
        for rec in loaded {
            self.record_edit(rec);
        }
    }

    fn rebuild_index(&mut self) {
        self.by_block.clear();
        for (idx, rec) in self.records.iter().enumerate() {
            self.by_block
                .entry(rec.block_id.clone())
                .or_default()
                .push(idx);
        }
    }

    /// Returns all edit records for `block_id` ordered chronologically.
    pub fn edits_for_block(&self, block_id: &MemoryBlockId) -> Vec<&CoreEditRecord> {
        let Some(indices) = self.by_block.get(block_id) else {
            return Vec::new();
        };
        indices
            .iter()
            .filter_map(|&idx| self.records.get(idx))
            .collect()
    }

    /// Returns all edit records falling inside `window`, optionally filtered by `block_id`.
    pub fn edits_in_window(
        &self,
        window: TimeWindow,
        block_filter: Option<&MemoryBlockId>,
    ) -> Vec<&CoreEditRecord> {
        match block_filter {
            Some(block_id) => self
                .edits_for_block(block_id)
                .into_iter()
                .filter(|r| window.contains(r.timestamp_ms))
                .collect(),
            None => self
                .records
                .iter()
                .filter(|r| window.contains(r.timestamp_ms))
                .collect(),
        }
    }

    /// Reconstructs the exact content of `block_id` at `target_revision` if retained in history.
    pub fn reconstruct_value_at_revision(
        &self,
        block_id: &MemoryBlockId,
        target_revision: Revision,
    ) -> Option<String> {
        let edits = self.edits_for_block(block_id);
        for rec in edits.iter().rev() {
            if rec.new_revision == target_revision {
                return Some(rec.new_value.clone());
            }
            if rec.previous_revision == target_revision {
                return Some(rec.previous_value.clone());
            }
        }
        None
    }

    /// Computes a unified line diff between any two retained revisions of `block_id`.
    pub fn diff_between_revisions(
        &self,
        block_id: &MemoryBlockId,
        from_rev: Revision,
        to_rev: Revision,
    ) -> Result<String, CognitiveMemoryError> {
        let from_val = self
            .reconstruct_value_at_revision(block_id, from_rev)
            .ok_or_else(|| CognitiveMemoryError::RevisionNotFound {
                label: block_id.0.clone(),
                revision: from_rev.value(),
            })?;
        let to_val = self
            .reconstruct_value_at_revision(block_id, to_rev)
            .ok_or_else(|| CognitiveMemoryError::RevisionNotFound {
                label: block_id.0.clone(),
                revision: to_rev.value(),
            })?;
        Ok(compute_unified_line_diff(&from_val, &to_val))
    }

    /// Aggregates breakdown metrics across all retained edit records.
    pub fn stats(&self) -> EditJournalStats {
        let mut stats = EditJournalStats {
            total_edits: self.records.len(),
            distinct_blocks_edited: self.by_block.len(),
            ..EditJournalStats::default()
        };
        for rec in &self.records {
            match rec.kind {
                CoreEditKind::Append { .. } => stats.append_count += 1,
                CoreEditKind::Replace { .. } => stats.replace_count += 1,
                CoreEditKind::Rethink => stats.rethink_count += 1,
                CoreEditKind::Rollback { .. } => stats.rollback_count += 1,
            }
        }
        stats
    }
}

/// Staged mutation command within an atomic `CoreEditTransaction`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum StagedCoreMutation {
    Append {
        label: String,
        addition: String,
        separator: Option<String>,
        expected_revision: Option<Revision>,
    },
    Replace {
        label: String,
        old_content: String,
        new_content: String,
        expected_revision: Option<Revision>,
    },
    Rethink {
        label: String,
        synthesized_content: String,
        rationale: String,
        expected_revision: Option<Revision>,
    },
}

/// Executes a batch of Core Memory self-edits atomically: if any mutation fails validation,
/// optimistic revision check, or aggregate token budget limits, neither `CoreMemoryBank` nor
/// `CoreEditJournal` is modified.
#[derive(Debug, Clone, Default)]
pub struct CoreEditTransaction {
    staged: Vec<StagedCoreMutation>,
}

impl CoreEditTransaction {
    pub fn new() -> Self {
        Self { staged: Vec::new() }
    }

    pub fn stage_append(
        mut self,
        label: impl Into<String>,
        addition: impl Into<String>,
        expected_revision: Option<Revision>,
    ) -> Self {
        self.staged.push(StagedCoreMutation::Append {
            label: label.into(),
            addition: addition.into(),
            separator: None,
            expected_revision,
        });
        self
    }

    pub fn stage_replace(
        mut self,
        label: impl Into<String>,
        old_content: impl Into<String>,
        new_content: impl Into<String>,
        expected_revision: Option<Revision>,
    ) -> Self {
        self.staged.push(StagedCoreMutation::Replace {
            label: label.into(),
            old_content: old_content.into(),
            new_content: new_content.into(),
            expected_revision,
        });
        self
    }

    pub fn stage_rethink(
        mut self,
        label: impl Into<String>,
        synthesized_content: impl Into<String>,
        rationale: impl Into<String>,
        expected_revision: Option<Revision>,
    ) -> Self {
        self.staged.push(StagedCoreMutation::Rethink {
            label: label.into(),
            synthesized_content: synthesized_content.into(),
            rationale: rationale.into(),
            expected_revision,
        });
        self
    }

    pub fn len(&self) -> usize {
        self.staged.len()
    }

    pub fn is_empty(&self) -> bool {
        self.staged.is_empty()
    }

    /// Applies all staged mutations on shadow clones first, committing to `bank` and `journal`
    /// only when the entire sequence succeeds.
    pub fn commit(
        self,
        bank: &mut CoreMemoryBank,
        journal: &mut CoreEditJournal,
    ) -> Result<Vec<SelfEditOutcome>, CognitiveMemoryError> {
        if self.staged.is_empty() {
            return Ok(Vec::new());
        }
        let mut shadow_bank = bank.clone();
        let mut shadow_journal = journal.clone();
        let mut outcomes = Vec::with_capacity(self.staged.len());

        for op in self.staged {
            let outcome = match op {
                StagedCoreMutation::Append {
                    label,
                    addition,
                    separator,
                    expected_revision,
                } => shadow_bank.core_memory_append(
                    &label,
                    &addition,
                    separator.as_deref(),
                    expected_revision,
                    Some(&mut shadow_journal),
                )?,
                StagedCoreMutation::Replace {
                    label,
                    old_content,
                    new_content,
                    expected_revision,
                } => shadow_bank.core_memory_replace(
                    &label,
                    &old_content,
                    &new_content,
                    expected_revision,
                    Some(&mut shadow_journal),
                )?,
                StagedCoreMutation::Rethink {
                    label,
                    synthesized_content,
                    rationale,
                    expected_revision,
                } => shadow_bank.core_memory_rethink(
                    &label,
                    &synthesized_content,
                    &rationale,
                    expected_revision,
                    Some(&mut shadow_journal),
                )?,
            };
            outcomes.push(outcome);
        }

        *bank = shadow_bank;
        *journal = shadow_journal;
        Ok(outcomes)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DiffEdit<'a> {
    Equal(&'a str),
    Delete(&'a str),
    Insert(&'a str),
}

/// Computes a compact unified line diff (`@@ -old +new @@`) using dynamic-programming LCS
/// with prefix/suffix trimming so unchanged outer lines are skipped in `O(changed)` space.
pub fn compute_unified_line_diff(old_text: &str, new_text: &str) -> String {
    if old_text == new_text {
        return String::new();
    }
    let old_lines: Vec<&str> = if old_text.is_empty() {
        Vec::new()
    } else {
        old_text.lines().collect()
    };
    let new_lines: Vec<&str> = if new_text.is_empty() {
        Vec::new()
    } else {
        new_text.lines().collect()
    };

    let mut prefix = 0usize;
    while prefix < old_lines.len()
        && prefix < new_lines.len()
        && old_lines[prefix] == new_lines[prefix]
    {
        prefix += 1;
    }

    let mut old_end = old_lines.len();
    let mut new_end = new_lines.len();
    while old_end > prefix
        && new_end > prefix
        && old_lines[old_end - 1] == new_lines[new_end - 1]
    {
        old_end -= 1;
        new_end -= 1;
    }

    let mid_old = &old_lines[prefix..old_end];
    let mid_new = &new_lines[prefix..new_end];

    let mut edits: Vec<DiffEdit<'_>> = Vec::new();
    let ctx_before_start = prefix.saturating_sub(2);
    for &line in &old_lines[ctx_before_start..prefix] {
        edits.push(DiffEdit::Equal(line));
    }

    // Bounded LCS DP matrix on the changed interior window
    const MAX_DP_CELLS: usize = 65_536;
    if mid_old.len().saturating_mul(mid_new.len()) <= MAX_DP_CELLS {
        let rows = mid_old.len() + 1;
        let cols = mid_new.len() + 1;
        let mut dp = vec![0u32; rows * cols];
        for i in (0..mid_old.len()).rev() {
            for j in (0..mid_new.len()).rev() {
                let val = if mid_old[i] == mid_new[j] {
                    dp[(i + 1) * cols + (j + 1)] + 1
                } else {
                    dp[(i + 1) * cols + j].max(dp[i * cols + (j + 1)])
                };
                dp[i * cols + j] = val;
            }
        }
        let mut i = 0usize;
        let mut j = 0usize;
        while i < mid_old.len() && j < mid_new.len() {
            if mid_old[i] == mid_new[j] {
                edits.push(DiffEdit::Equal(mid_old[i]));
                i += 1;
                j += 1;
            } else if dp[(i + 1) * cols + j] >= dp[i * cols + (j + 1)] {
                edits.push(DiffEdit::Delete(mid_old[i]));
                i += 1;
            } else {
                edits.push(DiffEdit::Insert(mid_new[j]));
                j += 1;
            }
        }
        while i < mid_old.len() {
            edits.push(DiffEdit::Delete(mid_old[i]));
            i += 1;
        }
        while j < mid_new.len() {
            edits.push(DiffEdit::Insert(mid_new[j]));
            j += 1;
        }
    } else {
        for &line in mid_old {
            edits.push(DiffEdit::Delete(line));
        }
        for &line in mid_new {
            edits.push(DiffEdit::Insert(line));
        }
    }

    let ctx_after_end = (old_end + 2).min(old_lines.len());
    for &line in &old_lines[old_end..ctx_after_end] {
        edits.push(DiffEdit::Equal(line));
    }

    let old_start_no = if old_lines.is_empty() {
        0
    } else {
        ctx_before_start + 1
    };
    let new_start_no = if new_lines.is_empty() {
        0
    } else {
        ctx_before_start + 1
    };
    let old_count = edits
        .iter()
        .filter(|e| matches!(e, DiffEdit::Equal(_) | DiffEdit::Delete(_)))
        .count();
    let new_count = edits
        .iter()
        .filter(|e| matches!(e, DiffEdit::Equal(_) | DiffEdit::Insert(_)))
        .count();

    let mut out = String::new();
    use std::fmt::Write as _;
    let _ = writeln!(
        &mut out,
        "@@ -{},{} +{},{} @@",
        old_start_no, old_count, new_start_no, new_count
    );
    for edit in edits {
        match edit {
            DiffEdit::Equal(line) => {
                let _ = writeln!(&mut out, " {line}");
            }
            DiffEdit::Delete(line) => {
                let _ = writeln!(&mut out, "-{line}");
            }
            DiffEdit::Insert(line) => {
                let _ = writeln!(&mut out, "+{line}");
            }
        }
    }
    if out.ends_with('\n') {
        out.pop();
    }
    out
}
