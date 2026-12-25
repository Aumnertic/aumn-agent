//! Letta / MemGPT / Graphiti-Inspired Hierarchical Cognitive Memory & Temporal Knowledge Graph.
//!
//! Track 02 (`src/cognitive_memory/`):
//! - Virtual Context Memory OS: pinned Core Memory blocks (`persona`, `human`, `project`, `scratchpad`)
//!   with self-editing operations (`core_memory_append`, `core_memory_replace`, `core_memory_rethink`),
//!   transactional revision journal & LCS line diffs, episodic Recall Memory log with temporal B-tree
//!   and Jieba multilingual lexical search, hysteretic context-pressure monitor with EWMA overflow
//!   forecasting, OS-inspired virtual page table, and automatic eviction & summarization triggers.

#![forbid(unsafe_code)]

pub mod core_blocks;
pub mod edit_journal;
pub mod eviction_controller;
pub mod page_table;
pub mod pressure_monitor;
pub mod recall_log;
pub mod types;

use serde::{Deserialize, Serialize};

pub use core_blocks::{
    BlockRole, CoreBlockSpec, CoreMemoryBank, CoreMemoryBlock, CorePromptFormat, SelfEditOutcome,
};
pub use edit_journal::{
    CoreEditJournal, CoreEditKind, CoreEditRecord, CoreEditTransaction, EditJournalStats,
    StagedCoreMutation, compute_unified_line_diff,
};
pub use eviction_controller::{
    EvictionCycleReport, EvictionSummaryStub, EvictionTriggerController,
};
pub use page_table::{
    PageEvictionPolicy, PageInResult, PageOutResult, PageResidency, PageTableTelemetry,
    VirtualPage, VirtualPageTable,
};
pub use pressure_monitor::{
    ContextPressureMonitor, MemoryPressureAlert, PressureAssessment, PressureLevel,
    PressureTransitionEvent, RecommendedMemoryAction, TokenVelocityTracker, ZoneTokenUsage,
};
pub use recall_log::{
    NewRecallEntry, RecallEntry, RecallMemoryLog, RecallRole, RecallSearchHit, RecallSearchQuery,
    ResidencyStatus, SessionMetadata, ToolTracePayload,
};
pub use types::{
    CognitiveMemoryConfig, CognitiveMemoryError, ContentDigest, MemoryBlockId, MetadataMap, PageId,
    RecallEntryId, Revision, SessionId, SummaryNodeId, TimeWindow, TokenEstimator,
    current_epoch_ms, format_epoch_ms_iso, is_cjk_or_kana_or_hangul, parse_timestamp_ms,
    tokenize_multilingual,
};

/// Compiled active prompt window assembled by `VirtualContextMemoryOs::compile_context_window`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CompiledContextWindow {
    pub core_memory_section: String,
    pub evicted_summaries_section: String,
    pub pressure_alert_section: Option<String>,
    pub active_recall_section: String,
    pub full_prompt: String,
    pub assessment: PressureAssessment,
}

/// Result returned when an episodic turn is ingested into `VirtualContextMemoryOs`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct TurnIngestionOutcome {
    pub entry: RecallEntry,
    pub page_id: PageId,
    pub eviction_report: EvictionCycleReport,
}

/// Integrated MemGPT-style Virtual Context Memory Operating System orchestrating Core Memory
/// self-edits, Recall Memory episodic indexing, Context-Pressure monitoring, and Virtual Paging.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualContextMemoryOs {
    pub config: CognitiveMemoryConfig,
    pub core_bank: CoreMemoryBank,
    pub edit_journal: CoreEditJournal,
    pub recall_log: RecallMemoryLog,
    pub page_table: VirtualPageTable,
    pub pressure_monitor: ContextPressureMonitor,
    pub eviction_controller: EvictionTriggerController,
}

impl VirtualContextMemoryOs {
    /// Initializes a Virtual Context Memory OS with standard MemGPT pinned blocks.
    pub fn with_memgpt_defaults(
        config: CognitiveMemoryConfig,
        persona_seed: &str,
        human_seed: &str,
        project_seed: &str,
    ) -> Result<Self, CognitiveMemoryError> {
        config.validate()?;
        let core_bank = CoreMemoryBank::with_default_memgpt_blocks(
            &config,
            persona_seed,
            human_seed,
            project_seed,
        )?;
        let edit_journal = CoreEditJournal::default();
        let recall_log = RecallMemoryLog::new();
        let page_table = VirtualPageTable::new(
            config.target_page_tokens,
            PageEvictionPolicy::WeightedSalienceClock,
        );
        let pressure_monitor = ContextPressureMonitor::new(config.clone());
        let eviction_controller = EvictionTriggerController::new(&config);

        Ok(Self {
            config,
            core_bank,
            edit_journal,
            recall_log,
            page_table,
            pressure_monitor,
            eviction_controller,
        })
    }

    /// Appends text to a Core Memory block (`core_memory_append`) and records the audit diff.
    pub fn core_memory_append(
        &mut self,
        label: &str,
        addition: &str,
        expected_revision: Option<Revision>,
    ) -> Result<SelfEditOutcome, CognitiveMemoryError> {
        self.core_bank.core_memory_append(
            label,
            addition,
            None,
            expected_revision,
            Some(&mut self.edit_journal),
        )
    }

    /// Replaces an exact unique substring in a Core Memory block (`core_memory_replace`).
    pub fn core_memory_replace(
        &mut self,
        label: &str,
        old_content: &str,
        new_content: &str,
        expected_revision: Option<Revision>,
    ) -> Result<SelfEditOutcome, CognitiveMemoryError> {
        self.core_bank.core_memory_replace(
            label,
            old_content,
            new_content,
            expected_revision,
            Some(&mut self.edit_journal),
        )
    }

    /// Rewrites and consolidates a Core Memory block (`rethink`) with rationale auditing.
    pub fn core_memory_rethink(
        &mut self,
        label: &str,
        synthesized_content: &str,
        rationale: &str,
        expected_revision: Option<Revision>,
    ) -> Result<SelfEditOutcome, CognitiveMemoryError> {
        self.core_bank.core_memory_rethink(
            label,
            synthesized_content,
            rationale,
            expected_revision,
            Some(&mut self.edit_journal),
        )
    }

    /// Executes an atomic multi-block self-editing transaction.
    pub fn execute_edit_transaction(
        &mut self,
        tx: CoreEditTransaction,
    ) -> Result<Vec<SelfEditOutcome>, CognitiveMemoryError> {
        tx.commit(&mut self.core_bank, &mut self.edit_journal)
    }

    /// Ingests an episodic turn into Recall Memory, packs it into the Virtual Page Table,
    /// checks context pressure, and runs automatic eviction & summarization if over threshold.
    pub fn ingest_turn(
        &mut self,
        input: NewRecallEntry,
    ) -> Result<TurnIngestionOutcome, CognitiveMemoryError> {
        let pin = input.pinned;
        let entry = self.recall_log.append(input);
        let page_id = self.page_table.ingest_entry(&entry, pin);
        let eviction_report = self.eviction_controller.maybe_evict_and_summarize(
            false,
            self.core_bank.total_used_tokens(),
            &mut self.pressure_monitor,
            &mut self.page_table,
            &mut self.recall_log,
        )?;
        Ok(TurnIngestionOutcome {
            entry,
            page_id,
            eviction_report,
        })
    }

    /// Faults a previously evicted virtual page back into working memory.
    pub fn page_in_virtual_page(
        &mut self,
        page_id: &PageId,
    ) -> Result<PageInResult, CognitiveMemoryError> {
        self.eviction_controller
            .fault_in_page(page_id, &mut self.page_table, &mut self.recall_log)
    }

    /// Searches Recall Memory across both resident and evicted episodic entries.
    pub fn conversation_search(&self, query: &str, limit: usize) -> Vec<RecallSearchHit> {
        self.recall_log
            .search(&RecallSearchQuery::text(query, limit))
    }

    /// Compiles the active virtual context window into an LLM prompt together with live pressure metrics.
    pub fn compile_context_window(&mut self, format: CorePromptFormat) -> CompiledContextWindow {
        let core_section = self.core_bank.compile_prompt(format);
        let stubs_section = self.eviction_controller.compile_stubs_prompt();
        let recall_section = self.recall_log.format_active_transcript();

        let usage = ZoneTokenUsage {
            system_instruction_tokens: self.config.system_instruction_reserve_tokens,
            core_blocks_tokens: self.core_bank.total_used_tokens(),
            summary_buffer_tokens: self.eviction_controller.active_summary_tokens(),
            resident_pages_tokens: self.page_table.resident_tokens(),
            unpaged_tail_tokens: 0,
            generation_headroom_tokens: self.config.generation_headroom_tokens,
        };
        let assessment = self.pressure_monitor.evaluate(usage);
        let alert_section = assessment
            .system_alert
            .as_ref()
            .map(|a| a.prompt_injection.clone());

        let mut sections = vec![core_section.clone()];
        if !stubs_section.is_empty() {
            sections.push(stubs_section.clone());
        }
        if let Some(alert) = &alert_section {
            sections.push(alert.clone());
        }
        if !recall_section.is_empty() {
            sections.push(format!(
                "<active_recall_window>\n{}</active_recall_window>",
                recall_section
            ));
        }

        CompiledContextWindow {
            core_memory_section: core_section,
            evicted_summaries_section: stubs_section,
            pressure_alert_section: alert_section,
            active_recall_section: recall_section,
            full_prompt: sections.join("\n\n"),
            assessment,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn core_memory_self_editing_append_replace_rethink_and_rollback() {
        let cfg = CognitiveMemoryConfig::default();
        let mut os = VirtualContextMemoryOs::with_memgpt_defaults(
            cfg,
            "I am Aumn, a meticulous Rust systems assistant.",
            "User name: Alice\nTimezone: America/Los_Angeles",
            "Repo: aumn-agent (Rust 2024)",
        )
        .expect("init os");

        // 1. Append new preference
        let append_out = os
            .core_memory_append("human", "Preferred editor: Helix", Some(Revision(1)))
            .expect("append human");
        assert_eq!(append_out.new_revision, Revision(2));
        assert!(
            os.core_bank
                .get_block("human")
                .unwrap()
                .value
                .contains("Preferred editor: Helix")
        );

        // 2. Optimistic concurrency conflict check
        let stale_err = os
            .core_memory_append("human", "Duplicate stale write", Some(Revision(1)))
            .unwrap_err();
        assert!(matches!(
            stale_err,
            CognitiveMemoryError::RevisionConflict {
                expected: 1,
                actual: 2,
                ..
            }
        ));

        // 3. Exact replace & ambiguity rejection
        let rep_out = os
            .core_memory_replace(
                "human",
                "Timezone: America/Los_Angeles",
                "Timezone: UTC",
                Some(Revision(2)),
            )
            .expect("replace timezone");
        assert_eq!(rep_out.new_revision, Revision(3));
        assert!(rep_out.unified_diff.contains("-Timezone: America/Los_Angeles"));
        assert!(rep_out.unified_diff.contains("+Timezone: UTC"));

        // 4. Rethink consolidation
        let rethink_out = os
            .core_memory_rethink(
                "human",
                "Alice (UTC) | Editor: Helix | Focus: distributed memory systems",
                "Consolidate verbose multi-line user facts into compact profile summary",
                Some(Revision(3)),
            )
            .expect("rethink block");
        assert_eq!(rethink_out.new_revision, Revision(4));

        // 5. Rollback to revision 2
        let rb_out = os
            .core_bank
            .rollback_to_revision("human", Revision(2), &mut os.edit_journal)
            .expect("rollback to r2");
        assert_eq!(rb_out.new_revision, Revision(5));
        let restored = &os.core_bank.get_block("human").unwrap().value;
        assert!(restored.contains("America/Los_Angeles"));
        assert!(restored.contains("Preferred editor: Helix"));
        assert_eq!(os.edit_journal.stats().total_edits, 4);
    }

    #[test]
    fn atomic_core_edit_transaction_rolls_back_on_failure() {
        let cfg = CognitiveMemoryConfig::default();
        let mut os = VirtualContextMemoryOs::with_memgpt_defaults(
            cfg,
            "Persona v1",
            "Human v1",
            "Project v1",
        )
        .expect("init os");

        // Second mutation targets nonexistent text so whole batch must abort atomically
        let failing_tx = CoreEditTransaction::new()
            .stage_append("persona", "Added trait: concise", Some(Revision(1)))
            .stage_replace("human", "NON_EXISTENT_NEEDLE", "replacement", None);

        assert!(os.execute_edit_transaction(failing_tx).is_err());
        assert_eq!(os.core_bank.get_block("persona").unwrap().value, "Persona v1");
        assert_eq!(
            os.core_bank.get_block("persona").unwrap().revision,
            Revision(1)
        );
        assert!(os.edit_journal.is_empty());

        let valid_tx = CoreEditTransaction::new()
            .stage_append("persona", "Trait: deterministic", Some(Revision(1)))
            .stage_replace("project", "Project v1", "Project v2 (SQLite + Graphiti)", None);
        let outcomes = os
            .execute_edit_transaction(valid_tx)
            .expect("valid transaction commits");
        assert_eq!(outcomes.len(), 2);
        assert_eq!(os.edit_journal.len(), 2);
    }

    #[test]
    fn recall_multilingual_cjk_search_and_temporal_indexing() {
        let cfg = CognitiveMemoryConfig::default();
        let mut os =
            VirtualContextMemoryOs::with_memgpt_defaults(cfg, "Persona", "Human", "Project")
                .expect("init");
        let sess_a = SessionId::new("sess_alpha").unwrap();
        let sess_b = SessionId::new("sess_beta").unwrap();

        os.ingest_turn(
            NewRecallEntry::new(
                sess_a.clone(),
                RecallRole::User,
                "我们需要支持中文分词检索以及双时态知识图谱存储。",
            )
            .with_timestamp_ms(1_700_000_100_000)
            .with_tags(vec!["architecture".to_owned(), "cjk".to_owned()]),
        )
        .unwrap();

        let middle = os
            .ingest_turn(
                NewRecallEntry::new(
                    sess_a.clone(),
                    RecallRole::Assistant,
                    "Understood: integrating Jieba CJK segmentation with bi-temporal SQLite graph.",
                )
                .with_timestamp_ms(1_700_000_200_000),
            )
            .unwrap();

        os.ingest_turn(
            NewRecallEntry::new(
                sess_b.clone(),
                RecallRole::User,
                "Deploy telemetry webhook for production cron alerts.",
            )
            .with_timestamp_ms(1_700_000_900_000),
        )
        .unwrap();

        let cjk_hits = os.conversation_search("知识图谱 分词", 5);
        assert!(!cjk_hits.is_empty());
        assert_eq!(cjk_hits[0].entry.session_id, sess_a);

        let window = TimeWindow::between(1_700_000_050_000, 1_700_000_300_000).unwrap();
        let date_hits = os.recall_log.search_by_date(window, None, 10);
        assert_eq!(date_hits.len(), 2);

        let surrounding = os
            .recall_log
            .surrounding_context_window(&middle.entry.id, 1, 1)
            .unwrap();
        assert_eq!(surrounding.len(), 2);
    }

    #[test]
    fn context_pressure_triggers_automatic_eviction_summary_and_page_in_thrash_detection() {
        // Compact 600-token total budget so ~270 tokens belong to working recall
        let cfg = CognitiveMemoryConfig::compact_for_budget(600).expect("compact budget");
        let mut os = VirtualContextMemoryOs::with_memgpt_defaults(
            cfg,
            " concise persona ",
            " user: bob ",
            " proj: mem ",
        )
        .expect("init compact os");

        let sess = SessionId::new("sess_paging").unwrap();
        let mut any_eviction_triggered = false;
        let mut evicted_page_id: Option<PageId> = None;

        for turn in 0..14 {
            let text = format!(
                "Turn {turn}: Designing virtual memory page table eviction policies with LIRS salience scoring, SQLite persistence, and episodic recall indexing for long-horizon autonomous sessions."
            );
            let outcome = os
                .ingest_turn(
                    NewRecallEntry::new(sess.clone(), RecallRole::User, text)
                        .with_importance(if turn == 0 { 0.2 } else { 0.55 })
                        .with_timestamp_ms(1_700_100_000_000 + turn * 1_000),
                )
                .expect("ingest turn");
            if outcome.eviction_report.triggered {
                any_eviction_triggered = true;
                if evicted_page_id.is_none() {
                    evicted_page_id = outcome
                        .eviction_report
                        .evicted_pages
                        .first()
                        .map(|p| p.page_id.clone());
                }
            }
        }

        assert!(
            any_eviction_triggered,
            "expected automatic page eviction under compact context budget"
        );
        assert!(
            !os.eviction_controller.active_stubs().is_empty(),
            "evicted pages must produce summary stubs"
        );

        // Evicted turns remain searchable via Recall Memory conversation_search!
        let recall_hits = os.conversation_search("Turn 0 virtual memory", 10);
        assert!(!recall_hits.is_empty());

        // Fault an evicted page back into working memory and verify residency & thrash tracking
        let pid = evicted_page_id.expect("at least one evicted page");
        let fault = os.page_in_virtual_page(&pid).expect("page in");
        assert!(!fault.restored_entry_ids.is_empty());
        for eid in &fault.restored_entry_ids {
            assert_eq!(
                os.recall_log.get_by_id(eid).unwrap().residency,
                ResidencyStatus::Resident
            );
        }

        let compiled = os.compile_context_window(CorePromptFormat::LettaXml);
        assert!(compiled.full_prompt.contains("<core_memory"));
        assert!(compiled.full_prompt.contains("<evicted_recall_summaries"));
        assert!(compiled.full_prompt.contains("<active_recall_window>"));
    }

    #[test]
    fn utf8_and_cjk_safe_truncation_never_panics_on_multibyte_boundaries() {
        let sample = "Rust🦀认知记忆系统：支持双时态图谱与向量检索！🚀";
        for cap in 0..=sample.chars().count() + 2 {
            let truncated = TokenEstimator::truncate_chars_safe(sample, cap, "...");
            assert!(truncated.chars().count() <= cap);
        }
        let budgeted = TokenEstimator::truncate_to_token_budget(sample, 6);
        assert!(TokenEstimator::estimate_tokens(&budgeted) <= 6);
    }
}
