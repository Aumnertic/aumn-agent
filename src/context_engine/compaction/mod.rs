//! Claude-Code-Style Lossless Context Compaction & Session State Foundations.
//!
//! Submodules:
//! - [`tool_integrity`]: Bijection analyzer, atomic `ToolUse <-> ToolResult` span partitioner,
//!   and deterministic interrupted-turn transcript healer.
//! - [`state_extractor`]: Incremental structured session ledger tracking active goals, modified
//!   files, architectural decisions, unresolved build/test errors (with auto-resolution on build
//!   pass), and user constraints/prohibitions.

pub mod state_extractor;
pub mod tool_integrity;

pub use state_extractor::{
    DecisionRecord, FileOpKind, GoalEntry, GoalStatus, ModifiedFileEntry, SessionStateExtractor,
    StructuredSessionState, UnresolvedErrorRecord, UserConstraintRecord,
};
pub use tool_integrity::{
    AtomicMessageSpan, ToolCallEdge, ToolIntegrityEnforcer, ToolIntegrityReport, ToolPairStatus,
    TranscriptRepairAction,
};

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::context_engine::types::{ContentPart, ContextMessage};

    #[test]
    fn tool_integrity_enforcer_repairs_orphans_duplicates_and_partitions_atomic_spans() {
        let enforcer = ToolIntegrityEnforcer::new();

        // Construct a corrupted transcript:
        // [0] User prompt
        // [1] Orphaned tool_result (no matching tool_use)
        // [2] Assistant invoking call_1 and call_2 in parallel
        // [3] Tool result for call_1
        // [4] Duplicate tool result for call_1 (call_2 was interrupted!)
        // [5] User follow-up
        let mut parallel_use = ContextMessage::assistant_tool_use(
            2,
            "call_1",
            "read_file",
            json!({"path": "src/lib.rs"}),
        );
        parallel_use.parts.push(ContentPart::ToolUse {
            call_id: "call_2".to_owned(),
            tool_name: "run_cargo".to_owned(),
            arguments: json!({"cmd": "cargo check"}),
        });

        let corrupted = vec![
            ContextMessage::user(1, "Inspect src/lib.rs and run cargo check"),
            ContextMessage::tool_result(1, "ghost_call", Some("bash".to_owned()), "orphan", false),
            parallel_use,
            ContextMessage::tool_result(
                2,
                "call_1",
                Some("read_file".to_owned()),
                "pub mod doctor;",
                false,
            ),
            ContextMessage::tool_result(
                2,
                "call_1",
                Some("read_file".to_owned()),
                "duplicate payload",
                false,
            ),
            ContextMessage::user(3, "Continue please"),
        ];

        let report_before = enforcer.analyze(&corrupted);
        assert!(!report_before.is_clean());
        assert_eq!(report_before.orphaned_results, vec!["ghost_call".to_owned()]);
        assert_eq!(report_before.orphaned_uses, vec!["call_2".to_owned()]);
        assert_eq!(report_before.duplicate_results, vec!["call_1".to_owned()]);

        let (healed, actions) = enforcer.repair(&corrupted);
        assert!(actions.len() >= 3);
        let report_after = enforcer.analyze(&healed);
        assert!(report_after.is_clean());
        assert_eq!(report_after.matched_pairs, 2);

        // Atomic span partitioning must keep parallel_use + synthetic call_2 result + call_1 result in ONE span!
        let spans = enforcer.partition_atomic_spans(&healed);
        assert_eq!(spans.len(), 3); // [user1], [assistant(call_1,call_2) + synth_call_2 + res_call_1], [user3]
        assert_eq!(spans[1].message_count(), 3);
        assert_eq!(spans[1].call_ids.len(), 2);
    }

    #[test]
    fn state_extractor_captures_constraints_files_decisions_and_auto_clears_fixed_errors() {
        let extractor = SessionStateExtractor::new();
        let transcript_phase1 = vec![
            ContextMessage::user(
                1,
                "Implement context compactor in src/context_engine/compaction/mod.rs.\nDo NOT touch Cargo.toml or Cargo.lock.\nAll tests MUST pass with 0 errors.",
            ),
            ContextMessage::assistant(
                1,
                "Decision: we will use atomic tool-pair spans so tool_result is never orphaned.",
            ),
            ContextMessage::assistant_tool_use(
                2,
                "c_write",
                "write_to_file",
                json!({"TargetFile": "src/context_engine/compaction/mod.rs"}),
            ),
            ContextMessage::tool_result(
                2,
                "c_write",
                Some("write_to_file".to_owned()),
                "ok",
                false,
            ),
            ContextMessage::assistant_tool_use(
                3,
                "c_test1",
                "run_command",
                json!({"cmd": "cargo test"}),
            ),
            ContextMessage::tool_result(
                3,
                "c_test1",
                Some("run_command".to_owned()),
                "error[E0425]: cannot find value `missing_ident` in `src/context_engine/compaction/mod.rs:19`",
                true,
            ),
        ];

        let state1 = extractor.extract(None, &transcript_phase1);
        assert!(!state1.active_goals.is_empty());
        assert!(state1.user_constraints.iter().any(|c| c.is_prohibition));
        assert_eq!(state1.key_decisions.len(), 1);
        assert_eq!(
            state1.mutated_file_paths(),
            vec!["src/context_engine/compaction/mod.rs".to_owned()]
        );
        assert_eq!(state1.unresolved_errors.len(), 1);
        assert!(state1.unresolved_errors[0].diagnostic.contains("E0425"));

        // Phase 2: fix file and observe passing `cargo test` -> unresolved_errors auto-clears!
        let transcript_phase2 = vec![
            ContextMessage::assistant_tool_use(
                4,
                "c_edit",
                "replace_file_content",
                json!({"TargetFile": "src/context_engine/compaction/mod.rs"}),
            ),
            ContextMessage::tool_result(4, "c_edit", Some("replace_file_content".to_owned()), "ok", false),
            ContextMessage::tool_result(
                5,
                "c_test2",
                Some("run_command".to_owned()),
                "running 12 tests\ntest result: ok. 12 passed; 0 failed",
                false,
            ),
        ];

        let state2 = extractor.extract(Some(&state1), &transcript_phase2);
        assert!(state2.unresolved_errors.is_empty());
        assert_eq!(state2.resolved_errors_count, 1);
        let xml = state2.render_xml_ledger();
        assert!(xml.contains("PROHIBITION"));
        assert!(xml.contains("src/context_engine/compaction/mod.rs"));
    }
}
