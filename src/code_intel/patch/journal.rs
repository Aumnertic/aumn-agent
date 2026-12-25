use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::code_intel::patch::types::PatchFailureReason;
use crate::code_intel::types::FileOutline;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileJournalRecord {
    pub file_path: String,
    pub rename_to: Option<String>,
    pub before_content: Option<String>,
    pub before_sha256: Option<String>,
    pub after_content: Option<String>,
    pub after_sha256: Option<String>,
}

impl FileJournalRecord {
    pub fn from_transition(
        file_path: impl Into<String>,
        rename_to: Option<String>,
        before_content: Option<String>,
        after_content: Option<String>,
    ) -> Self {
        let before_sha256 = before_content.as_deref().map(FileOutline::compute_sha256);
        let after_sha256 = after_content.as_deref().map(FileOutline::compute_sha256);
        Self {
            file_path: file_path.into(),
            rename_to,
            before_content,
            before_sha256,
            after_content,
            after_sha256,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JournalEntry {
    pub transaction_id: String,
    pub timestamp_ms: u64,
    pub description: String,
    pub records: Vec<FileJournalRecord>,
}

impl JournalEntry {
    pub fn new(description: impl Into<String>, records: Vec<FileJournalRecord>) -> Self {
        let timestamp_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as u64);
        Self {
            transaction_id: Uuid::new_v4().to_string(),
            timestamp_ms,
            description: description.into(),
            records,
        }
    }
}

/// Bounded undo/redo transaction journal with optional append-only JSONL disk persistence.
#[derive(Debug, Clone)]
pub struct EditJournal {
    max_entries: usize,
    undo_stack: VecDeque<JournalEntry>,
    redo_stack: Vec<JournalEntry>,
    backing_jsonl: Option<PathBuf>,
}

impl Default for EditJournal {
    fn default() -> Self {
        Self::new(64)
    }
}

impl EditJournal {
    pub fn new(max_entries: usize) -> Self {
        Self {
            max_entries: max_entries.max(1),
            undo_stack: VecDeque::new(),
            redo_stack: Vec::new(),
            backing_jsonl: None,
        }
    }

    pub fn with_jsonl_file(max_entries: usize, path: impl Into<PathBuf>) -> Result<Self, PatchFailureReason> {
        let path = path.into();
        let mut journal = Self::new(max_entries);
        if path.exists() {
            let raw = fs::read_to_string(&path).map_err(|e| PatchFailureReason::IoFailure {
                path: path.display().to_string(),
                message: e.to_string(),
            })?;
            for line in raw.lines().filter(|l| !l.trim().is_empty()) {
                let entry: JournalEntry = serde_json::from_str(line).map_err(|e| {
                    PatchFailureReason::MalformedPatch {
                        message: format!("corrupted journal JSONL entry: {e}"),
                    }
                })?;
                if journal.undo_stack.len() >= journal.max_entries {
                    journal.undo_stack.pop_front();
                }
                journal.undo_stack.push_back(entry);
            }
        }
        journal.backing_jsonl = Some(path);
        Ok(journal)
    }

    pub fn record_commit(&mut self, entry: JournalEntry) -> Result<(), PatchFailureReason> {
        if let Some(jsonl_path) = &self.backing_jsonl {
            if let Some(parent) = jsonl_path.parent() {
                fs::create_dir_all(parent).map_err(|e| PatchFailureReason::IoFailure {
                    path: parent.display().to_string(),
                    message: e.to_string(),
                })?;
            }
            let serialized = serde_json::to_string(&entry).map_err(|e| {
                PatchFailureReason::IoFailure {
                    path: jsonl_path.display().to_string(),
                    message: e.to_string(),
                }
            })?;
            let mut file = OpenOptions::new()
                .create(true)
                .append(true)
                .open(jsonl_path)
                .map_err(|e| PatchFailureReason::IoFailure {
                    path: jsonl_path.display().to_string(),
                    message: e.to_string(),
                })?;
            writeln!(file, "{serialized}").map_err(|e| PatchFailureReason::IoFailure {
                path: jsonl_path.display().to_string(),
                message: e.to_string(),
            })?;
        }
        self.redo_stack.clear();
        if self.undo_stack.len() >= self.max_entries {
            self.undo_stack.pop_front();
        }
        self.undo_stack.push_back(entry);
        Ok(())
    }

    pub fn undo_depth(&self) -> usize {
        self.undo_stack.len()
    }

    pub fn redo_depth(&self) -> usize {
        self.redo_stack.len()
    }

    pub fn entries(&self) -> impl Iterator<Item = &JournalEntry> {
        self.undo_stack.iter()
    }

    /// Atomically reverts the most recent committed transaction on `workspace_root`,
    /// verifying on-disk post-image SHA-256 hashes first so external user edits are never clobbered.
    pub fn undo_last(&mut self, workspace_root: &Path) -> Result<Option<JournalEntry>, PatchFailureReason> {
        let Some(entry) = self.undo_stack.back().cloned() else {
            return Ok(None);
        };

        // Pre-flight verification across every record in reverse commit order.
        for rec in entry.records.iter().rev() {
            let current_rel = rec.rename_to.as_deref().unwrap_or(&rec.file_path);
            let full_path = resolve_confined_path(workspace_root, current_rel)?;
            match &rec.after_sha256 {
                Some(expected_hash) => {
                    let actual_content =
                        fs::read_to_string(&full_path).map_err(|_| PatchFailureReason::TargetFileNotFound {
                            path: current_rel.to_string(),
                        })?;
                    let actual_hash = FileOutline::compute_sha256(&actual_content);
                    if &actual_hash != expected_hash {
                        return Err(PatchFailureReason::PreImageHashMismatch {
                            path: current_rel.to_string(),
                            expected_sha256: expected_hash.clone(),
                            actual_sha256: actual_hash,
                        });
                    }
                }
                None => {
                    if full_path.exists() {
                        return Err(PatchFailureReason::TargetFileAlreadyExists {
                            path: current_rel.to_string(),
                        });
                    }
                }
            }
        }

        // Apply inverse filesystem transitions.
        for rec in entry.records.iter().rev() {
            if let Some(renamed) = &rec.rename_to {
                let renamed_full = resolve_confined_path(workspace_root, renamed)?;
                if renamed_full.exists() {
                    fs::remove_file(&renamed_full).map_err(|e| PatchFailureReason::IoFailure {
                        path: renamed.clone(),
                        message: e.to_string(),
                    })?;
                }
            }
            let orig_full = resolve_confined_path(workspace_root, &rec.file_path)?;
            match &rec.before_content {
                Some(prev_text) => write_file_atomic(&orig_full, &rec.file_path, prev_text)?,
                None => {
                    if orig_full.exists() {
                        fs::remove_file(&orig_full).map_err(|e| PatchFailureReason::IoFailure {
                            path: rec.file_path.clone(),
                            message: e.to_string(),
                        })?;
                    }
                }
            }
        }

        let popped = self.undo_stack.pop_back().unwrap();
        self.redo_stack.push(popped.clone());
        Ok(Some(popped))
    }

    /// Re-applies the most recently undone transaction after verifying pre-images match on disk.
    pub fn redo_next(&mut self, workspace_root: &Path) -> Result<Option<JournalEntry>, PatchFailureReason> {
        let Some(entry) = self.redo_stack.last().cloned() else {
            return Ok(None);
        };

        for rec in &entry.records {
            let orig_full = resolve_confined_path(workspace_root, &rec.file_path)?;
            match &rec.before_sha256 {
                Some(expected_hash) => {
                    let actual_content =
                        fs::read_to_string(&orig_full).map_err(|_| PatchFailureReason::TargetFileNotFound {
                            path: rec.file_path.clone(),
                        })?;
                    let actual_hash = FileOutline::compute_sha256(&actual_content);
                    if &actual_hash != expected_hash {
                        return Err(PatchFailureReason::PreImageHashMismatch {
                            path: rec.file_path.clone(),
                            expected_sha256: expected_hash.clone(),
                            actual_sha256: actual_hash,
                        });
                    }
                }
                None => {
                    if orig_full.exists() {
                        return Err(PatchFailureReason::TargetFileAlreadyExists {
                            path: rec.file_path.clone(),
                        });
                    }
                }
            }
        }

        for rec in &entry.records {
            let orig_full = resolve_confined_path(workspace_root, &rec.file_path)?;
            if let Some(renamed) = &rec.rename_to {
                if orig_full.exists() {
                    fs::remove_file(&orig_full).map_err(|e| PatchFailureReason::IoFailure {
                        path: rec.file_path.clone(),
                        message: e.to_string(),
                    })?;
                }
                let dst_full = resolve_confined_path(workspace_root, renamed)?;
                if let Some(new_text) = &rec.after_content {
                    write_file_atomic(&dst_full, renamed, new_text)?;
                }
            } else {
                match &rec.after_content {
                    Some(new_text) => write_file_atomic(&orig_full, &rec.file_path, new_text)?,
                    None => {
                        if orig_full.exists() {
                            fs::remove_file(&orig_full).map_err(|e| PatchFailureReason::IoFailure {
                                path: rec.file_path.clone(),
                                message: e.to_string(),
                            })?;
                        }
                    }
                }
            }
        }

        let redone = self.redo_stack.pop().unwrap();
        self.undo_stack.push_back(redone.clone());
        Ok(Some(redone))
    }
}

/// Confines a relative patch path strictly inside `workspace_root` rejecting `..` escapes or absolute paths.
pub fn resolve_confined_path(
    workspace_root: &Path,
    rel_path: &str,
) -> Result<PathBuf, PatchFailureReason> {
    let trimmed = rel_path.trim();
    if trimmed.is_empty() || trimmed.starts_with('/') || trimmed.contains('\0') {
        return Err(PatchFailureReason::PathEscapeRejected {
            path: rel_path.to_string(),
        });
    }
    let mut normalized = PathBuf::new();
    for comp in Path::new(trimmed).components() {
        match comp {
            std::path::Component::Normal(part) => normalized.push(part),
            std::path::Component::CurDir => {}
            _ => {
                return Err(PatchFailureReason::PathEscapeRejected {
                    path: rel_path.to_string(),
                });
            }
        }
    }
    if normalized.as_os_str().is_empty() {
        return Err(PatchFailureReason::PathEscapeRejected {
            path: rel_path.to_string(),
        });
    }
    Ok(workspace_root.join(normalized))
}

/// Writes `content` to a sibling temp file in the target directory and atomically renames into place.
pub fn write_file_atomic(
    full_path: &Path,
    display_path: &str,
    content: &str,
) -> Result<(), PatchFailureReason> {
    let parent = full_path.parent().ok_or_else(|| PatchFailureReason::IoFailure {
        path: display_path.to_string(),
        message: "missing parent directory".to_string(),
    })?;
    fs::create_dir_all(parent).map_err(|e| PatchFailureReason::IoFailure {
        path: display_path.to_string(),
        message: e.to_string(),
    })?;

    let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| {
        PatchFailureReason::IoFailure {
            path: display_path.to_string(),
            message: e.to_string(),
        }
    })?;
    tmp.write_all(content.as_bytes())
        .and_then(|()| tmp.flush())
        .map_err(|e| PatchFailureReason::IoFailure {
            path: display_path.to_string(),
            message: e.to_string(),
        })?;
    tmp.persist(full_path).map_err(|e| PatchFailureReason::IoFailure {
        path: display_path.to_string(),
        message: e.error.to_string(),
    })?;
    Ok(())
}
