//! Multi-Format Fuzzy Patch & Transactional Edit Engine.
//!
//! Supports Git/POSIX Unified Diffs, Aider/Cline `SEARCH/REPLACE` blocks, and V4A structured patches
//! backed by a 4-level cascade matcher (`Exact` -> `LineTrimmed` -> `IndentNormalized` -> `FuzzyMyers`)
//! and a multi-file atomic filesystem transaction manager with journaled rollback/undo/redo.

pub mod applier;
pub mod cascade_matcher;
pub mod journal;
pub mod myers;
pub mod search_replace;
pub mod transaction;
pub mod types;
pub mod unified_diff;

pub use applier::{AppliedBuffer, BufferEncodingMeta, BufferPatchApplier};
pub use cascade_matcher::{CascadeMatcher, project_replacement_indentation, strip_min_indent};
pub use journal::{
    EditJournal, FileJournalRecord, JournalEntry, resolve_confined_path, write_file_atomic,
};
pub use myers::{
    EditOp, block_similarity, char_levenshtein_similarity, diff_lines_detailed, myers_diff_lines,
};
pub use search_replace::{
    detect_patch_dialect, parse_patch, parse_search_replace_blocks, parse_v4a_patch,
};
pub use transaction::{AtomicEditTransaction, TransactionPreview, workspace_root_of};
pub use types::{
    AppliedFileReceipt, CascadeConfig, DiffLine, FileEditKind, FilePatchSpec, MatchLevel,
    MatchResolution, PatchDialect, PatchFailureReason, SearchReplaceBlock, UnifiedHunk,
};
pub use unified_diff::{clean_diff_path, generate_unified_diff, parse_unified_diff};

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_four_level_cascade_matching_and_indentation_reprojection() {
        let original = "\
pub struct Service {
    pub retries: usize,
}

impl Service {
    pub fn execute(&self, input: &str) -> Result<String, String> {
        if input.is_empty() {
            let msg = format!(\"empty payload after {} tries\", self.retries);
            return Err(msg);
        }
        Ok(input.trim().to_uppercase())
    }
}
";
        // Level 3 test: SEARCH block is written with 0 base indentation while target block sits at 8 spaces!
        let sr_indent = "\
src/service.rs
<<<<<<< SEARCH
if input.is_empty() {
    let msg = format!(\"empty payload after {} tries\", self.retries);
    return Err(msg);
}
=======
if input.trim().is_empty() {
    return Err(\"blank payload\".to_string());
}
>>>>>>> REPLACE
";
        let specs = parse_patch(sr_indent, PatchDialect::Auto).unwrap();
        let applier = BufferPatchApplier::default();
        let applied = applier.apply_to_buffer(&specs[0], Some(original)).unwrap();
        assert_eq!(applied.receipt.resolutions[0].level, MatchLevel::IndentNormalized);
        let new_text = applied.new_content.unwrap();
        // Verify replacement lines were automatically re-indented to 8 and 12 spaces!
        assert!(new_text.contains("        if input.trim().is_empty() {\n            return Err(\"blank payload\".to_string());\n        }"));

        // Level 4 test: Fuzzy Myers match when minor comment/variable drift exists in target buffer.
        let sr_fuzzy = "\
src/service.rs
<<<<<<< SEARCH
        if input.is_empty() {
            let message = format!(\"empty payload after {} retries\", self.retries);
            return Err(message);
        }
=======
        if input.is_empty() {
            return Err(\"rejected\".to_string());
        }
>>>>>>> REPLACE
";
        let fuzzy_specs = parse_patch(sr_fuzzy, PatchDialect::SearchReplace).unwrap();
        let fuzzy_applied = applier.apply_to_buffer(&fuzzy_specs[0], Some(original)).unwrap();
        assert_eq!(fuzzy_applied.receipt.resolutions[0].level, MatchLevel::FuzzyMyers);
        assert!(fuzzy_applied.receipt.resolutions[0].similarity >= 0.82);
    }

    #[test]
    fn test_ambiguity_rejection_for_duplicate_candidates() {
        let duplicated = "\
fn alpha() {
    let count = compute_value(10);
    record_metric(count);
}

fn beta() {
    let count = compute_value(10);
    record_metric(count);
}
";
        let patch = "\
src/dup.rs
<<<<<<< SEARCH
    let count = compute_valor(10);
    record_metric(count);
=======
    record_metric(0);
>>>>>>> REPLACE
";
        let specs = parse_patch(patch, PatchDialect::Auto).unwrap();
        let applier = BufferPatchApplier::default();
        let err = applier.apply_to_buffer(&specs[0], Some(duplicated)).unwrap_err();
        assert!(matches!(
            err,
            PatchFailureReason::AmbiguousMatch {
                level: MatchLevel::FuzzyMyers,
                ..
            }
        ));
    }

    #[test]
    fn test_unified_diff_and_v4a_multi_file_atomic_transaction_with_undo_redo() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(
            root.join("src/math.rs"),
            "pub fn add(a: i32, b: i32) -> i32 {\n    a + b\n}\n",
        )
        .unwrap();
        std::fs::write(root.join("src/obsolete.rs"), "pub const OLD: usize = 1;\n").unwrap();

        let unified = "\
--- a/src/math.rs
+++ b/src/math.rs
@@ -1,3 +1,7 @@
 pub fn add(a: i32, b: i32) -> i32 {
     a + b
 }
+
+pub fn mul(a: i32, b: i32) -> i32 {
+    a * b
+}
";
        let v4a = "\
*** Begin Patch
*** Add File: src/extra.rs
+pub fn greet() -> &'static str {
+    \"hello\"
+}
*** Delete File: src/obsolete.rs
*** End Patch
";
        let journal_path = root.join(".aumn/edit_journal.jsonl");
        let mut journal = EditJournal::with_jsonl_file(16, &journal_path).unwrap();

        let mut tx = AtomicEditTransaction::new(root, "add mul, create extra, remove obsolete");
        tx.stage_patch_text(unified, PatchDialect::Auto).unwrap();
        tx.stage_patch_text(v4a, PatchDialect::Auto).unwrap();

        // Dry run must not touch disk.
        let preview = tx.dry_run().unwrap();
        assert_eq!(preview.receipts.len(), 3);
        assert!(!root.join("src/extra.rs").exists());
        assert!(root.join("src/obsolete.rs").exists());

        // Commit must apply all 3 files atomically.
        let committed = tx.commit(Some(&mut journal)).unwrap();
        assert_eq!(committed.receipts.len(), 3);
        assert!(root.join("src/extra.rs").exists());
        assert!(!root.join("src/obsolete.rs").exists());
        assert!(
            std::fs::read_to_string(root.join("src/math.rs"))
                .unwrap()
                .contains("pub fn mul")
        );
        assert_eq!(journal.undo_depth(), 1);

        // Undo reverts all 3 files cleanly.
        journal.undo_last(root).unwrap().unwrap();
        assert!(!root.join("src/extra.rs").exists());
        assert!(root.join("src/obsolete.rs").exists());
        assert!(
            !std::fs::read_to_string(root.join("src/math.rs"))
                .unwrap()
                .contains("pub fn mul")
        );

        // Redo re-applies all 3 files cleanly.
        journal.redo_next(root).unwrap().unwrap();
        assert!(root.join("src/extra.rs").exists());
        assert!(!root.join("src/obsolete.rs").exists());

        // Path traversal outside workspace root must be rejected.
        assert!(matches!(
            resolve_confined_path(root, "../escape.rs"),
            Err(PatchFailureReason::PathEscapeRejected { .. })
        ));
    }
}
