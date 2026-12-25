use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::code_intel::patch::applier::BufferPatchApplier;
use crate::code_intel::patch::journal::{
    EditJournal, FileJournalRecord, JournalEntry, resolve_confined_path, write_file_atomic,
};
use crate::code_intel::patch::search_replace::parse_patch;
use crate::code_intel::patch::types::{
    AppliedFileReceipt, CascadeConfig, FileEditKind, FilePatchSpec, PatchDialect,
    PatchFailureReason,
};
use crate::code_intel::types::FileOutline;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TransactionPreview {
    pub description: String,
    pub receipts: Vec<AppliedFileReceipt>,
    pub total_lines_added: usize,
    pub total_lines_removed: usize,
}

impl TransactionPreview {
    pub fn combined_unified_diff(&self) -> String {
        let mut out = String::new();
        for r in &self.receipts {
            if !r.unified_diff_preview.is_empty() {
                out.push_str(&r.unified_diff_preview);
                if !out.ends_with('\n') {
                    out.push('\n');
                }
            }
        }
        out
    }
}

#[derive(Debug, Clone)]
struct StagedTransition {
    spec: FilePatchSpec,
    full_source_path: PathBuf,
    full_dest_path: Option<PathBuf>,
    before_content: Option<String>,
    before_sha256: Option<String>,
    after_content: Option<String>,
    receipt: AppliedFileReceipt,
}

/// Multi-file atomic edit transaction staging unified diffs and `SEARCH/REPLACE` blocks
/// with pre-image concurrency validation and automatic mid-commit rollback.
pub struct AtomicEditTransaction {
    workspace_root: PathBuf,
    description: String,
    applier: BufferPatchApplier,
    specs: Vec<FilePatchSpec>,
}

impl AtomicEditTransaction {
    pub fn new(workspace_root: impl Into<PathBuf>, description: impl Into<String>) -> Self {
        Self::with_config(workspace_root, description, CascadeConfig::default())
    }

    pub fn with_config(
        workspace_root: impl Into<PathBuf>,
        description: impl Into<String>,
        config: CascadeConfig,
    ) -> Self {
        Self {
            workspace_root: workspace_root.into(),
            description: description.into(),
            applier: BufferPatchApplier::new(config),
            specs: Vec::new(),
        }
    }

    pub fn stage_patch_text(
        &mut self,
        patch_text: &str,
        dialect: PatchDialect,
    ) -> Result<usize, PatchFailureReason> {
        let parsed = parse_patch(patch_text, dialect)?;
        let count = parsed.len();
        self.specs.extend(parsed);
        Ok(count)
    }

    pub fn stage_spec(&mut self, spec: FilePatchSpec) {
        self.specs.push(spec);
    }

    pub fn stage_specs(&mut self, specs: impl IntoIterator<Item = FilePatchSpec>) {
        self.specs.extend(specs);
    }

    /// Evaluates all staged patches in memory without touching disk, supporting chained edits to the same file.
    pub fn dry_run(&self) -> Result<TransactionPreview, PatchFailureReason> {
        let transitions = self.prepare_transitions()?;
        let mut total_lines_added = 0usize;
        let mut total_lines_removed = 0usize;
        let mut receipts = Vec::with_capacity(transitions.len());

        for t in transitions {
            total_lines_added += t.receipt.lines_added;
            total_lines_removed += t.receipt.lines_removed;
            receipts.push(t.receipt);
        }

        Ok(TransactionPreview {
            description: self.description.clone(),
            receipts,
            total_lines_added,
            total_lines_removed,
        })
    }

    /// Commits all staged file edits atomically on disk and appends a rollback entry to `journal`.
    pub fn commit(
        &self,
        journal: Option<&mut EditJournal>,
    ) -> Result<TransactionPreview, PatchFailureReason> {
        let transitions = self.prepare_transitions()?;

        // Verify on-disk pre-image hashes right before committing to detect concurrent external modifications.
        for t in &transitions {
            match &t.before_sha256 {
                Some(expected) => {
                    let current_raw = fs::read_to_string(&t.full_source_path).map_err(|_| {
                        PatchFailureReason::TargetFileNotFound {
                            path: t.spec.file_path.clone(),
                        }
                    })?;
                    let actual = FileOutline::compute_sha256(&current_raw);
                    if &actual != expected {
                        return Err(PatchFailureReason::PreImageHashMismatch {
                            path: t.spec.file_path.clone(),
                            expected_sha256: expected.clone(),
                            actual_sha256: actual,
                        });
                    }
                }
                None => {
                    if t.full_source_path.exists() {
                        return Err(PatchFailureReason::TargetFileAlreadyExists {
                            path: t.spec.file_path.clone(),
                        });
                    }
                }
            }
            if let Some(dst) = &t.full_dest_path
                && dst != &t.full_source_path
                && dst.exists()
            {
                return Err(PatchFailureReason::TargetFileAlreadyExists {
                    path: dst.display().to_string(),
                });
            }
        }

        // Execute atomic writes while tracking completed steps for instant rollback if any step fails.
        let mut completed: Vec<&StagedTransition> = Vec::with_capacity(transitions.len());
        let commit_res: Result<(), PatchFailureReason> = (|| {
            for t in &transitions {
                match (&t.spec.kind, &t.after_content, &t.full_dest_path) {
                    (FileEditKind::Create | FileEditKind::Modify, Some(text), _) => {
                        write_file_atomic(&t.full_source_path, &t.spec.file_path, text)?;
                    }
                    (FileEditKind::Rename { to_path }, Some(text), Some(dst_full)) => {
                        write_file_atomic(dst_full, to_path, text)?;
                        if dst_full != &t.full_source_path && t.full_source_path.exists() {
                            fs::remove_file(&t.full_source_path).map_err(|e| {
                                PatchFailureReason::IoFailure {
                                    path: t.spec.file_path.clone(),
                                    message: e.to_string(),
                                }
                            })?;
                        }
                    }
                    (FileEditKind::Delete, None, _) => {
                        if t.full_source_path.exists() {
                            fs::remove_file(&t.full_source_path).map_err(|e| {
                                PatchFailureReason::IoFailure {
                                    path: t.spec.file_path.clone(),
                                    message: e.to_string(),
                                }
                            })?;
                        }
                    }
                    _ => {}
                }
                completed.push(t);
            }
            Ok(())
        })();

        if let Err(err) = commit_res {
            rollback_completed_transitions(&completed);
            return Err(err);
        }

        let mut records = Vec::with_capacity(transitions.len());
        let mut receipts = Vec::with_capacity(transitions.len());
        let mut total_lines_added = 0usize;
        let mut total_lines_removed = 0usize;

        for t in transitions {
            let rename_to = match &t.spec.kind {
                FileEditKind::Rename { to_path } => Some(to_path.clone()),
                _ => None,
            };
            records.push(FileJournalRecord::from_transition(
                t.spec.file_path,
                rename_to,
                t.before_content,
                t.after_content,
            ));
            total_lines_added += t.receipt.lines_added;
            total_lines_removed += t.receipt.lines_removed;
            receipts.push(t.receipt);
        }

        if let Some(j) = journal {
            j.record_commit(JournalEntry::new(self.description.clone(), records))?;
        }

        Ok(TransactionPreview {
            description: self.description.clone(),
            receipts,
            total_lines_added,
            total_lines_removed,
        })
    }

    fn prepare_transitions(&self) -> Result<Vec<StagedTransition>, PatchFailureReason> {
        // Coalesce sequential `Modify` specs targeting the same file path into a virtual overlay buffer
        // so multiple patches to one file within a single transaction compose deterministically.
        let mut virtual_fs: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut initial_disk_snapshot: BTreeMap<String, Option<String>> = BTreeMap::new();
        let mut order: Vec<String> = Vec::new();
        let mut latest_kind: BTreeMap<String, FileEditKind> = BTreeMap::new();
        let mut per_file_receipts: BTreeMap<String, AppliedFileReceipt> = BTreeMap::new();

        for spec in &self.specs {
            let src_full = resolve_confined_path(&self.workspace_root, &spec.file_path)?;
            if !virtual_fs.contains_key(&spec.file_path) {
                let disk_text = if src_full.exists() {
                    Some(fs::read_to_string(&src_full).map_err(|e| {
                        PatchFailureReason::IoFailure {
                            path: spec.file_path.clone(),
                            message: e.to_string(),
                        }
                    })?)
                } else {
                    None
                };
                initial_disk_snapshot.insert(spec.file_path.clone(), disk_text.clone());
                virtual_fs.insert(spec.file_path.clone(), disk_text);
                order.push(spec.file_path.clone());
            }

            let cur_state = virtual_fs.get(&spec.file_path).cloned().flatten();
            let applied = self.applier.apply_to_buffer(spec, cur_state.as_deref())?;
            virtual_fs.insert(spec.file_path.clone(), applied.new_content);
            latest_kind.insert(spec.file_path.clone(), spec.kind.clone());

            per_file_receipts
                .entry(spec.file_path.clone())
                .and_modify(|existing| {
                    existing.after_sha256 = applied.receipt.after_sha256.clone();
                    existing.lines_added += applied.receipt.lines_added;
                    existing.lines_removed += applied.receipt.lines_removed;
                    existing.resolutions.extend(applied.receipt.resolutions.clone());
                    existing.kind = applied.receipt.kind.clone();
                    existing.unified_diff_preview = applied.receipt.unified_diff_preview.clone();
                })
                .or_insert(applied.receipt);
        }

        let mut transitions = Vec::with_capacity(order.len());
        for rel_path in order {
            let full_source_path = resolve_confined_path(&self.workspace_root, &rel_path)?;
            let kind = latest_kind.remove(&rel_path).unwrap_or(FileEditKind::Modify);
            let full_dest_path = match &kind {
                FileEditKind::Rename { to_path } => {
                    Some(resolve_confined_path(&self.workspace_root, to_path)?)
                }
                _ => None,
            };
            let before_content = initial_disk_snapshot.remove(&rel_path).flatten();
            let before_sha256 = before_content.as_deref().map(FileOutline::compute_sha256);
            let after_content = virtual_fs.remove(&rel_path).flatten();
            let mut receipt = per_file_receipts.remove(&rel_path).unwrap();
            receipt.before_sha256 = before_sha256.clone();

            transitions.push(StagedTransition {
                spec: FilePatchSpec {
                    file_path: rel_path,
                    kind,
                    blocks: Vec::new(),
                },
                full_source_path,
                full_dest_path,
                before_content,
                before_sha256,
                after_content,
                receipt,
            });
        }

        Ok(transitions)
    }
}

fn rollback_completed_transitions(completed: &[&StagedTransition]) {
    for t in completed.iter().rev() {
        if let Some(dst) = &t.full_dest_path {
            let _ = fs::remove_file(dst);
        }
        match &t.before_content {
            Some(orig) => {
                let _ = write_file_atomic(&t.full_source_path, &t.spec.file_path, orig);
            }
            None => {
                let _ = fs::remove_file(&t.full_source_path);
            }
        }
    }
}

pub fn workspace_root_of(tx: &AtomicEditTransaction) -> &Path {
    &tx.workspace_root
}
