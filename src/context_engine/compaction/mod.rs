//! Claude-Code-Style Lossless Context Compaction, Archive Recall, Session Handoff & Branch Forking.
//!
//! Submodules:
//! - [`tool_integrity`]: Bijection analyzer, atomic `ToolUse <-> ToolResult` span partitioner,
//!   and deterministic interrupted-turn transcript healer.
//! - [`state_extractor`]: Incremental structured session ledger tracking active goals, modified
//!   files, architectural decisions, unresolved build/test errors, and user constraints.
//! - [`archive_vault`]: Content-addressed verbatim span store (in-memory + optional SQLite durable
//!   storage) with Okapi BM25 indexing and SHA-256 verified portable bundles.
//! - [`micro_compact`]: KV-cache-friendly Tier-1 micro-compactor deduplicating superseded file
//!   reads and collapsing stale execution outputs while keeping `call_id` pairs intact.
//! - [`prompt_synthesizer`]: LLM summarization prompt generator, zero-drop invariant guardrail,
//!   and deterministic extractive fallback renderer.
//! - [`tiers`]: Progressive 4-tier lossless history compactor (`Tier0`..`Tier3`).
//! - [`handoff`]: Cryptographically sealed cross-session / cross-agent context handoff packets.
//! - [`branch_fork`]: Tree-structured exploration branch forker, child-branch fold summarizer,
//!   and divergent file-write conflict detector.
//! - [`quality_audit`]: Mathematical post-compaction auditor enforcing tool bijection, complete
//!   turn coverage, pointer dereferenceability, and 100% critical fact retention.
//! - [`recall_hydrator`]: Token-budgeted hybrid Reciprocal Rank Fusion (RRF) recall hydrator.

pub mod archive_vault;
pub mod branch_fork;
pub mod handoff;
pub mod micro_compact;
pub mod prompt_synthesizer;
pub mod quality_audit;
pub mod recall_hydrator;
pub mod state_extractor;
pub mod tiers;
pub mod tool_integrity;

pub use archive_vault::{ArchivePointer, ArchiveVault, ArchivedSpanRecord, RecallQueryHit};
pub use branch_fork::{
    BranchConflictReport, BranchFoldOutcome, BranchResolution, ConversationBranch,
    SessionBranchManager,
};
pub use handoff::{
    ActionUrgency, HandoffBuilder, HandoffConfig, NextActionItem, RehydratedHandoffSession,
    SessionHandoffPacket,
};
pub use micro_compact::{MicroCompactConfig, MicroCompactStats, MicroCompactor};
pub use prompt_synthesizer::{
    CompactionPromptBuilder, GuardedCompactionDigest, PromptSynthesizerConfig,
};
pub use quality_audit::{
    AuditSeverity, AuditViolation, AuditViolationKind, CompactionAuditReport, CompactionAuditor,
    TurnCoverageLedger,
};
pub use recall_hydrator::{
    HydratedRecallPacket, RecallHydrator, RecallMode, RecallQuery, RecalledSpanView,
};
pub use state_extractor::{
    DecisionRecord, FileOpKind, GoalEntry, GoalStatus, ModifiedFileEntry, SessionStateExtractor,
    StructuredSessionState, UnresolvedErrorRecord, UserConstraintRecord,
};
pub use tiers::{CompactionOutcome, CompactionPolicy, CompactionTier, MultiTierCompactor};
pub use tool_integrity::{
    AtomicMessageSpan, ToolCallEdge, ToolIntegrityEnforcer, ToolIntegrityReport, ToolPairStatus,
    TranscriptRepairAction,
};

use crate::context_engine::Result;
use crate::context_engine::tokenizer::CalibratedTokenizer;
use crate::context_engine::types::{ContextMessage, ProviderFamily};

/// Stateful facade coordinating multi-tier lossless compaction, post-compaction quality auditing,
/// archive vault persistence, session handoff, and hybrid recall across a session's lifecycle.
#[derive(Debug)]
pub struct LosslessCompactionEngine {
    compactor: MultiTierCompactor,
    auditor: CompactionAuditor,
    extractor: SessionStateExtractor,
    handoff_builder: HandoffBuilder,
    hydrator: RecallHydrator,
    vault: ArchiveVault,
    state: StructuredSessionState,
    latest_summary: Option<String>,
}

impl Default for LosslessCompactionEngine {
    fn default() -> Self {
        Self::new(
            CompactionPolicy::default(),
            HandoffConfig::default(),
            ArchiveVault::new_in_memory(),
        )
    }
}

impl LosslessCompactionEngine {
    /// Initializes a new [`LosslessCompactionEngine`] over `vault`.
    pub fn new(
        policy: CompactionPolicy,
        handoff_config: HandoffConfig,
        vault: ArchiveVault,
    ) -> Self {
        Self {
            compactor: MultiTierCompactor::new(policy),
            auditor: CompactionAuditor::new(),
            extractor: SessionStateExtractor::new(),
            handoff_builder: HandoffBuilder::new(handoff_config),
            hydrator: RecallHydrator::new(),
            vault,
            state: StructuredSessionState::default(),
            latest_summary: None,
        }
    }

    /// Borrows the underlying [`ArchiveVault`].
    pub const fn vault(&self) -> &ArchiveVault {
        &self.vault
    }

    /// Mutably borrows the underlying [`ArchiveVault`].
    pub fn vault_mut(&mut self) -> &mut ArchiveVault {
        &mut self.vault
    }

    /// Borrows the current [`StructuredSessionState`].
    pub const fn session_state(&self) -> &StructuredSessionState {
        &self.state
    }

    /// Borrows the latest Tier-3 consolidated session summary, if any.
    pub fn latest_summary(&self) -> Option<&str> {
        self.latest_summary.as_deref()
    }

    /// Executes progressive multi-tier compaction AND verifies strict losslessness via
    /// [`CompactionAuditor`] before committing state updates.
    pub fn compact_and_verify(
        &mut self,
        messages: &[ContextMessage],
        target_free_tokens: usize,
        tokenizer: &CalibratedTokenizer,
        provider: ProviderFamily,
        model_id: &str,
        now_unix_ms: u64,
    ) -> Result<(CompactionOutcome, CompactionAuditReport)> {
        let pre_state = self.extractor.extract(Some(&self.state), messages);
        let outcome = self.compactor.compact_to_target(
            messages,
            Some(&pre_state),
            self.latest_summary.as_deref(),
            target_free_tokens,
            &mut self.vault,
            tokenizer,
            provider,
            model_id,
            now_unix_ms,
        )?;
        let report = self
            .auditor
            .audit_compaction(messages, &pre_state, &outcome, &self.vault);
        report.assert_strict_losslessness()?;

        self.state = outcome.session_state.clone();
        if let Some(ref s) = outcome.updated_session_summary {
            self.latest_summary = Some(s.clone());
        }
        Ok((outcome, report))
    }

    /// Executes a token-bounded recall query against the session's [`ArchiveVault`].
    pub fn recall(
        &self,
        query: &RecallQuery,
        tokenizer: &CalibratedTokenizer,
        provider: ProviderFamily,
        model_id: &str,
    ) -> Result<HydratedRecallPacket> {
        self.hydrator
            .hydrate(query, &self.vault, tokenizer, provider, model_id)
    }

    /// Packages the current session into a SHA-256 sealed [`SessionHandoffPacket`].
    pub fn export_handoff_packet(
        &mut self,
        source_session_id: impl Into<String>,
        target_agent_role: impl Into<String>,
        executive_brief: impl Into<String>,
        active_messages: &[ContextMessage],
        created_unix_ms: u64,
    ) -> Result<SessionHandoffPacket> {
        self.state = self.extractor.extract(Some(&self.state), active_messages);
        self.handoff_builder.build_packet(
            source_session_id,
            target_agent_role,
            executive_brief,
            &self.state,
            self.latest_summary.clone(),
            active_messages,
            &self.vault,
            created_unix_ms,
        )
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::context_engine::types::{ContentPart, ContextMessage};

    #[test]
    fn tool_integrity_enforcer_repairs_orphans_duplicates_and_partitions_atomic_spans() {
        let enforcer = ToolIntegrityEnforcer::new();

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

        let spans = enforcer.partition_atomic_spans(&healed);
        assert_eq!(spans.len(), 3);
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

        let transcript_phase2 = vec![
            ContextMessage::assistant_tool_use(
                4,
                "c_edit",
                "replace_file_content",
                json!({"TargetFile": "src/context_engine/compaction/mod.rs"}),
            ),
            ContextMessage::tool_result(
                4,
                "c_edit",
                Some("replace_file_content".to_owned()),
                "ok",
                false,
            ),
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
    }

    #[test]
    fn sqlite_archive_vault_and_multi_tier_lossless_compaction_pass_strict_audit() {
        let vault = ArchiveVault::open_sqlite_in_memory().expect("sqlite in-mem vault");
        let mut policy = CompactionPolicy::default();
        policy.protected_tail_atomic_spans = 2;
        policy.episode_chunk_spans = 2;
        policy.tier3_rollup_episode_threshold = 2;
        policy.micro_compact.min_payload_bytes = 200;

        let mut engine = LosslessCompactionEngine::new(policy, HandoffConfig::default(), vault);
        let tok = CalibratedTokenizer::default();

        let mut history = Vec::new();
        history.push(ContextMessage::user(
            1,
            "Build lossless compactor in src/context_engine/compaction/tiers.rs. NEVER orphan tool_result blocks.",
        ));
        // Repeated reads of the same file across early turns + tool pairs across 10 turns
        for turn in 2..=11 {
            let call_id = format!("call_read_{turn}");
            history.push(ContextMessage::assistant_tool_use(
                turn,
                &call_id,
                "view_file",
                json!({"path": "src/context_engine/compaction/tiers.rs"}),
            ));
            let payload = format!(
                "// File revision at turn {turn} with unique marker alpha_omega_{turn}\n{}",
                "pub fn helper_line() -> usize { 42 }\n".repeat(18)
            );
            history.push(ContextMessage::tool_result(
                turn,
                &call_id,
                Some("view_file".to_owned()),
                payload,
                false,
            ));
            history.push(ContextMessage::assistant(
                turn,
                format!("Decision: verified invariants at turn {turn}."),
            ));
        }
        history.push(ContextMessage::assistant_tool_use(
            12,
            "call_write_final",
            "write_to_file",
            json!({"TargetFile": "src/context_engine/compaction/tiers.rs"}),
        ));
        history.push(ContextMessage::tool_result(
            12,
            "call_write_final",
            Some("write_to_file".to_owned()),
            "written 416 lines",
            false,
        ));

        let (outcome, audit) = engine
            .compact_and_verify(
                &history,
                2500,
                &tok,
                ProviderFamily::Anthropic,
                "claude-sonnet-4",
                1_700_000_000_000,
            )
            .expect("lossless compaction + audit must pass");

        assert!(audit.passed_lossless_invariants);
        assert!(outcome.tokens_freed >= 1500);
        assert_eq!(audit.turn_coverage.missing_unarchived_turns, Vec::<usize>::new());
        assert!(engine.vault().span_count() >= 2);

        // Hybrid RRF recall must locate `alpha_omega_4` from archived turns within token budget!
        let recall_q = RecallQuery::hybrid(
            "alpha_omega_4",
            Some("src/context_engine/compaction/tiers.rs".to_owned()),
            600,
        );
        let recalled = engine
            .recall(&recall_q, &tok, ProviderFamily::Anthropic, "claude-sonnet-4")
            .expect("recall ok");
        assert!(recalled.total_used_tokens <= 600);
        assert!(!recalled.spans.is_empty());
        assert!(recalled.formatted_xml_block.contains("alpha_omega_4"));

        // Export SHA-256 sealed handoff packet and rehydrate into a brand-new session vault!
        let packet = engine
            .export_handoff_packet(
                "sess_author_01",
                "verifier",
                "Ready for verification of lossless compaction stack",
                &outcome.compacted_messages,
                1_700_000_050_000,
            )
            .expect("handoff packet");

        let mut tampered = packet.clone();
        tampered.executive_brief = "corrupted brief".to_owned();
        let builder = HandoffBuilder::default();
        assert!(builder.verify_packet(&tampered).is_err());

        let mut receiver_vault = ArchiveVault::new_in_memory();
        let rehydrated = builder
            .rehydrate_packet(packet, &mut receiver_vault)
            .expect("rehydrate clean packet");
        assert!(rehydrated.imported_archive_spans >= 2);
        assert!(rehydrated.session_summary_block.contains("NEVER orphan tool_result"));
    }

    #[test]
    fn branch_fork_manager_detects_write_conflicts_and_folds_child_exploration() {
        let tok = CalibratedTokenizer::default();
        let mut vault = ArchiveVault::new_in_memory();
        let mut mgr = SessionBranchManager::new_with_root(
            "main",
            vec![ContextMessage::user(1, "Investigate parser slowdown")],
            StructuredSessionState::default(),
        );

        let br_a = mgr
            .fork_branch("main", "regex-backtrack", "Check if regex backtracking causes latency")
            .expect("fork A");
        let br_b = mgr
            .fork_branch("main", "alloc-churn", "Check if Vec reallocation causes latency")
            .expect("fork B");

        mgr.append_message(
            &br_a,
            ContextMessage::assistant_tool_use(
                2,
                "ca_1",
                "replace_file_content",
                json!({"TargetFile": "src/context_engine/tokenizer.rs"}),
            ),
        )
        .expect("append a1");
        mgr.append_message(
            &br_a,
            ContextMessage::tool_result(2, "ca_1", Some("replace_file_content".to_owned()), "ok", false),
        )
        .expect("append a2");

        mgr.append_message(
            &br_b,
            ContextMessage::assistant_tool_use(
                2,
                "cb_1",
                "replace_file_content",
                json!({"TargetFile": "src/context_engine/tokenizer.rs"}),
            ),
        )
        .expect("append b1");
        mgr.append_message(
            &br_b,
            ContextMessage::tool_result(2, "cb_1", Some("replace_file_content".to_owned()), "ok", false),
        )
        .expect("append b2");

        let conflict = mgr.diff_branches(&br_a, &br_b).expect("diff branches");
        assert!(conflict.has_file_write_conflicts());
        assert_eq!(
            conflict.overlapping_mutated_files,
            vec!["src/context_engine/tokenizer.rs".to_owned()]
        );

        let fold = mgr
            .fold_branch_into_parent(
                &br_a,
                BranchResolution::HypothesisConfirmed,
                "Confirmed linear char scanner eliminates backtracking completely.",
                &mut vault,
                &tok,
                ProviderFamily::Anthropic,
                "claude-sonnet-4",
                1_700_000_100_000,
            )
            .expect("fold branch A");
        assert_eq!(fold.delta_turns_collapsed, 2);
        assert!(vault.contains(&fold.archive_pointer.archive_id));

        let main_msgs = mgr.materialize_full_transcript("main").expect("main transcript");
        assert_eq!(main_msgs.len(), 2);
        assert!(
            main_msgs[1]
                .flattened_text()
                .contains("Confirmed linear char scanner")
        );
    }
}
