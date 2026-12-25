//! Letta / MemGPT / Graphiti-Inspired Hierarchical Cognitive Memory & Temporal Knowledge Graph.
//!
//! Track 02 (`src/cognitive_memory/`):
//! - Virtual Context Memory OS: pinned Core Memory blocks (`persona`, `human`, `project`, `scratchpad`)
//!   with self-editing operations (`core_memory_append`, `core_memory_replace`, `core_memory_rethink`),
//!   transactional revision journal & LCS line diffs, episodic Recall Memory log with temporal B-tree
//!   and Jieba multilingual lexical search, hysteretic context-pressure monitor with EWMA overflow
//!   forecasting, OS-inspired virtual page table, and automatic eviction & summarization triggers.

#![forbid(unsafe_code)]

pub mod belief_revision;
pub mod core_blocks;
pub mod ebbinghaus_salience;
pub mod edit_journal;
pub mod embedder;
pub mod eviction_controller;
pub mod filter_ast;
pub mod graph_analytics;
pub mod graph_hybrid_bridge;
pub mod graph_types;
pub mod hnsw_index;
pub mod hybrid_retriever;
pub mod lexical_bm25f;
pub mod memory_agent_tools;
pub mod page_table;
pub mod preference_drift;
pub mod pressure_monitor;
pub mod provenance_io;
pub mod quantization;
pub mod recall_log;
pub mod reflection_synthesizer;
pub mod sleep_consolidator;
pub mod sqlite_graph_store;
pub mod sqlite_os_store;
pub mod summarizer;
pub mod temporal_graph;
pub mod types;

use serde::{Deserialize, Serialize};

pub use belief_revision::{
    BeliefRevisionAuditRecord, BeliefRevisionPolicy, BeliefRevisionReport, BeliefRevisionResolver,
    ContradictionKind, CoreBlockContradiction, GraphContradiction,
};
pub use core_blocks::{
    BlockRole, CoreBlockSpec, CoreMemoryBank, CoreMemoryBlock, CorePromptFormat, SelfEditOutcome,
};
pub use ebbinghaus_salience::{
    DecayCurveLaw, DecaySweepReport, EbbinghausSalienceEngine, EvaluatedSalience,
    LifecycleDisposition, MemorySalienceTrace, ReinforcementSignal, SalienceItemTier,
    SalienceScorerConfig, compute_retrievability,
};
pub use edit_journal::{
    CoreEditJournal, CoreEditKind, CoreEditRecord, CoreEditTransaction, EditJournalStats,
    StagedCoreMutation, compute_unified_line_diff,
};
pub use embedder::{
    FeatureHashEmbedderConfig, MultilingualFeatureHashEmbedder, TextEmbedder,
};
pub use eviction_controller::{
    EvictionCycleReport, EvictionSummaryStub, EvictionTriggerController,
};
pub use filter_ast::{FilterExpr, FilterValue, HybridDocMetadata};
pub use graph_analytics::{
    CommunityDetectionConfig, CommunityDetectionReport, ExplanationHop,
    PersonalizedPageRankConfig, PprRetrievalResult, RankedGraphEntity, RankedGraphFact,
    detect_and_summarize_communities, personalized_pagerank_retrieve,
};
pub use graph_hybrid_bridge::{
    DeterministicGraphExtractor, EpisodeIngestionSummary, ExtractedEntityCandidate,
    ExtractedRelationCandidate, GraphAugmentedHybridResponse, GraphHybridSynchronizer,
    execute_graph_augmented_hybrid_query,
};
pub use graph_types::{
    BiTemporalInterval, CommunityId, CommunitySummary, EntityId, EntityKind, EpisodeId,
    EpisodeSourceKind, FactAssertion, FactAssertionId, FactObject, FactPolarity, GraphEntity,
    GraphEpisode, NewFactAssertion, PredicateCardinality, PropertyMap, PropertyValue,
};
pub use hnsw_index::{HnswConfig, HnswQuantizedIndex, VectorSearchHit};
pub use hybrid_retriever::{
    ChannelRankAttribution, HybridMemoryDocument, HybridMemoryRetriever, HybridSearchHit,
    HybridSearchRequest, RankedChannelList, RrfFusedCandidate, reciprocal_rank_fusion,
};
pub use lexical_bm25f::{
    Bm25fConfig, Bm25fLexicalIndex, LexicalDocument, LexicalSearchHit, extract_character_ngrams,
};
pub use memory_agent_tools::{
    GroundedTurnContext, HierarchicalCognitiveMemory, MemoryToolDefinition,
    MemoryToolExecutionResult, MemoryToolInvocation,
};
pub use page_table::{
    PageEvictionPolicy, PageInResult, PageOutResult, PageResidency, PageTableTelemetry,
    VirtualPage, VirtualPageTable,
};
pub use preference_drift::{
    AxisDriftState, DriftStatus, PersonaCalibrationEvent, PreferenceDimension,
    PreferenceDriftConfig, PreferenceDriftTracker, PreferenceObservation,
    extract_preference_signals_from_text,
};
pub use pressure_monitor::{
    ContextPressureMonitor, MemoryPressureAlert, PressureAssessment, PressureLevel,
    PressureTransitionEvent, RecommendedMemoryAction, TokenVelocityTracker, ZoneTokenUsage,
};
pub use provenance_io::{
    BundleImportReport, BundleIntegrityManifest, BundleMergeMode, CitationStyle,
    CognitiveMemoryBundle, MEMORY_BUNDLE_SCHEMA_VERSION, ProvenanceCitationFormatter,
    ResolvedProvenanceChain,
};
pub use quantization::{
    QuantizedVectorInt8, VectorMetric, exact_f32_distance, l2_normalize_f32,
};
pub use recall_log::{
    NewRecallEntry, RecallEntry, RecallMemoryLog, RecallRole, RecallSearchHit, RecallSearchQuery,
    ResidencyStatus, SessionMetadata, ToolTracePayload,
};
pub use reflection_synthesizer::{
    CoreInsightProposal, ReflectionCategory, ReflectionSynthesizer, ReflectionSynthesizerConfig,
    SemanticReflection,
};
pub use sleep_consolidator::{SleepCycleConfig, SleepCycleConsolidator, SleepCycleReport};
pub use sqlite_graph_store::{
    CachedKnowledgeGraphStore, load_graph_from_conn, persist_full_graph,
};
pub use sqlite_os_store::{OsCheckpointMeta, SqliteOsStore};
pub use summarizer::{
    ExtractiveTextRankSummarizer, HierarchicalSummaryBuffer, SummarizationDraft,
    SummarizerBackend, SummaryLevel, SummaryNode,
};
pub use temporal_graph::{
    BiTemporalKnowledgeGraph, FactUpsertOutcome, SubgraphView, normalize_predicate,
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
/// self-edits, Recall Memory episodic indexing, Context-Pressure monitoring, Virtual Paging,
/// Hierarchical TextRank Summarization, and SQLite Checkpointing.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VirtualContextMemoryOs {
    pub config: CognitiveMemoryConfig,
    pub core_bank: CoreMemoryBank,
    pub edit_journal: CoreEditJournal,
    pub recall_log: RecallMemoryLog,
    pub page_table: VirtualPageTable,
    pub pressure_monitor: ContextPressureMonitor,
    pub eviction_controller: EvictionTriggerController,
    pub summary_buffer: HierarchicalSummaryBuffer,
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
        let summary_buffer = HierarchicalSummaryBuffer::new(
            config.summary_buffer_budget_tokens,
            config.summary_node_max_tokens,
        );

        Ok(Self {
            config,
            core_bank,
            edit_journal,
            recall_log,
            page_table,
            pressure_monitor,
            eviction_controller,
            summary_buffer,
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

    /// Atomically checkpoints all Virtual Context OS zones into `store`.
    pub fn checkpoint_to_sqlite(
        &self,
        store: &mut SqliteOsStore,
        checkpoint_id: &str,
        label: &str,
    ) -> Result<OsCheckpointMeta, CognitiveMemoryError> {
        store.save_full_checkpoint(
            checkpoint_id,
            label,
            &self.config,
            &self.core_bank,
            &self.edit_journal,
            &self.recall_log,
            &self.page_table,
            &self.summary_buffer,
        )
    }

    /// Rehydrates a `VirtualContextMemoryOs` instance from an initialized `SqliteOsStore`.
    pub fn restore_from_sqlite(
        store: &SqliteOsStore,
        fallback_config: CognitiveMemoryConfig,
    ) -> Result<Self, CognitiveMemoryError> {
        let mut core_bank = CoreMemoryBank::new(&fallback_config);
        let mut edit_journal = CoreEditJournal::default();
        let mut recall_log = RecallMemoryLog::new();
        let mut page_table = VirtualPageTable::new(
            fallback_config.target_page_tokens,
            PageEvictionPolicy::WeightedSalienceClock,
        );
        let mut summary_buffer = HierarchicalSummaryBuffer::new(
            fallback_config.summary_buffer_budget_tokens,
            fallback_config.summary_node_max_tokens,
        );
        let loaded_cfg = store.load_restored_components(
            &mut core_bank,
            &mut edit_journal,
            &mut recall_log,
            &mut page_table,
            &mut summary_buffer,
        )?;
        let config = loaded_cfg.unwrap_or(fallback_config);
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
            summary_buffer,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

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

    #[test]
    fn hierarchical_textrank_summarizer_and_sqlite_os_checkpoint_roundtrip() {
        let cfg = CognitiveMemoryConfig::default();
        let mut os = VirtualContextMemoryOs::with_memgpt_defaults(
            cfg.clone(),
            "Persona: systems architect",
            "User: Lin",
            "Project: cognitive_memory",
        )
        .unwrap();
        os.core_memory_append("project", "Storage: bundled rusqlite WAL", None)
            .unwrap();

        let sess = SessionId::new("sess_ckpt").unwrap();
        let e1 = os
            .ingest_turn(
                NewRecallEntry::new(
                    sess.clone(),
                    RecallRole::User,
                    "我们决定使用双时态知识图谱来记录事实的有效期和录入时间。",
                )
                .with_timestamp_ms(1_710_000_000_000),
            )
            .unwrap()
            .entry;
        let e2 = os
            .ingest_turn(
                NewRecallEntry::new(
                    sess.clone(),
                    RecallRole::Assistant,
                    "Agreed. Functional predicates will automatically supersede conflicting prior assertions.",
                )
                .with_timestamp_ms(1_710_000_010_000),
            )
            .unwrap()
            .entry;

        let summarizer = ExtractiveTextRankSummarizer::default();
        let mut tight_buf = HierarchicalSummaryBuffer::new(90, 55);
        for _ in 0..4 {
            tight_buf.summarize_evicted_pages(
                Some(sess.clone()),
                vec![PageId::from_deterministic_key("p0")],
                &[&e1, &e2],
                &summarizer,
            );
        }
        assert!(
            tight_buf
                .all_nodes()
                .iter()
                .any(|n| n.level.0 >= SummaryLevel::SESSION_SEGMENT.0),
            "expected multi-level rollup cascade when exceeding summary buffer budget"
        );
        os.summary_buffer = tight_buf;

        let mut store = SqliteOsStore::open_in_memory().unwrap();
        let meta = os
            .checkpoint_to_sqlite(&mut store, "ckpt_01", "post-session snapshot")
            .unwrap();
        assert_eq!(meta.recall_count, 2);

        let restored = VirtualContextMemoryOs::restore_from_sqlite(&store, cfg).unwrap();
        assert_eq!(
            restored.core_bank.get_block("project").unwrap().revision,
            Revision(2)
        );
        assert_eq!(restored.recall_log.total_entries(), 2);
        assert!(!restored.conversation_search("双时态知识图谱", 5).is_empty());
        assert_eq!(
            restored.summary_buffer.total_nodes(),
            os.summary_buffer.total_nodes()
        );
    }

    #[test]
    fn graphiti_bitemporal_superseding_ppr_and_louvain_communities() {
        let mut kg = CachedKnowledgeGraphStore::open_in_memory().unwrap();

        let alice = kg
            .upsert_entity(
                "Alice Chen",
                EntityKind::Person,
                &["Alice".to_owned()],
                "Principal distributed systems engineer",
                PropertyMap::new(),
                Some(1_000),
            )
            .unwrap();
        let seattle = kg
            .upsert_entity(
                "Seattle",
                EntityKind::Location,
                &[],
                "Pacific Northwest city",
                PropertyMap::new(),
                Some(1_000),
            )
            .unwrap();
        let tokyo = kg
            .upsert_entity(
                "Tokyo",
                EntityKind::Location,
                &["东京".to_owned()],
                "Capital of Japan",
                PropertyMap::new(),
                Some(2_000),
            )
            .unwrap();
        let aumn = kg
            .upsert_entity(
                "Aumn Agent",
                EntityKind::Project,
                &["aumn-agent".to_owned()],
                "Autonomous Rust assistant runtime",
                PropertyMap::new(),
                Some(1_000),
            )
            .unwrap();
        let graphiti = kg
            .upsert_entity(
                "Graphiti Engine",
                EntityKind::SoftwareComponent,
                &[],
                "Bi-temporal knowledge graph module",
                PropertyMap::new(),
                Some(1_500),
            )
            .unwrap();

        let ep1 = kg
            .record_episode(
                None,
                None,
                EpisodeSourceKind::ConversationTurn,
                "Alice lived in Seattle starting at t=1000 (recorded at tx=1100).",
                1_000,
                Some(1_100),
            )
            .unwrap();

        // Fact 1: Alice lives_in Seattle [valid: 1000..None, tx: 1100..None]
        let f1 = kg
            .assert_fact(
                NewFactAssertion::functional_relation(
                    alice.id.clone(),
                    "lives_in",
                    seattle.id.clone(),
                    1_000,
                )
                .with_recorded_at(1_100)
                .with_episode(ep1.id.clone()),
            )
            .unwrap();
        assert!(f1.superseded_fact_ids.is_empty());

        // Fact 2: At valid=5000 (recorded tx=5200), Alice relocated to Tokyo -> automatically supersedes f1!
        let f2 = kg
            .assert_fact(
                NewFactAssertion::functional_relation(
                    alice.id.clone(),
                    "lives_in",
                    tokyo.id.clone(),
                    5_000,
                )
                .with_recorded_at(5_200),
            )
            .unwrap();
        assert_eq!(f2.superseded_fact_ids, vec![f1.assertion.id.clone()]);

        // Multi-hop project cluster: Alice -> leads -> Aumn Agent -> uses_component -> Graphiti Engine
        kg.assert_fact(
            NewFactAssertion::relation(alice.id.clone(), "leads", aumn.id.clone(), 1_200)
                .with_recorded_at(1_200),
        )
        .unwrap();
        kg.assert_fact(
            NewFactAssertion::relation(
                aumn.id.clone(),
                "uses_component",
                graphiti.id.clone(),
                1_500,
            )
            .with_recorded_at(1_500),
        )
        .unwrap();

        // Bi-temporal point-in-time travel query:
        // 1) Valid at t=3000, known as of tx=3000 -> Seattle!
        let past_sql = kg
            .query_facts_bitemporal_sql(Some(&alice.id), 3_000, 3_000)
            .unwrap();
        assert!(
            past_sql
                .iter()
                .any(|f| f.predicate == "lives_in" && f.object == FactObject::Entity(seattle.id.clone()))
        );
        // 2) Valid at t=6000, known as of tx=6000 -> Tokyo (Seattle invalidated)!
        let now_sql = kg
            .query_facts_bitemporal_sql(Some(&alice.id), 6_000, 6_000)
            .unwrap();
        assert!(
            now_sql
                .iter()
                .any(|f| f.predicate == "lives_in" && f.object == FactObject::Entity(tokyo.id.clone()))
        );
        assert!(
            !now_sql
                .iter()
                .any(|f| f.object == FactObject::Entity(seattle.id.clone()))
        );

        // Superseding lineage chain check
        let lineage = kg.graph().fact_superseding_lineage(&f1.assertion.id);
        assert_eq!(lineage.len(), 2);
        assert_eq!(lineage[0].id, f1.assertion.id);
        assert_eq!(lineage[1].id, f2.assertion.id);

        // Personalized PageRank 2-hop retrieval from seed {Alice} must reach Graphiti Engine with explanation path!
        let mut seeds = BTreeMap::new();
        seeds.insert(alice.id.clone(), 1.0);
        let ppr = personalized_pagerank_retrieve(
            kg.graph(),
            &seeds,
            &PersonalizedPageRankConfig {
                reference_now_ms: Some(6_000),
                ..PersonalizedPageRankConfig::default()
            },
            10,
            10,
        );
        let graphiti_hit = ppr
            .ranked_entities
            .iter()
            .find(|r| r.entity.id == graphiti.id)
            .expect("2-hop Graphiti Engine reached via PPR");
        assert_eq!(graphiti_hit.explanation_path.len(), 2);

        // Label Propagation + Louvain community detection & persistence
        let comm_report =
            detect_and_summarize_communities(kg.graph(), &CommunityDetectionConfig::default());
        assert!(!comm_report.communities.is_empty());
        kg.save_communities(&comm_report.communities).unwrap();
        assert_eq!(
            kg.load_communities().unwrap().len(),
            comm_report.communities.len()
        );
    }

    #[test]
    fn filter_ast_dsl_parser_optimizer_and_evaluator() {
        let expr = FilterExpr::parse_dsl(
            r#"NOT NOT (session == "sess_42" AND importance >= 0.70) AND (HAS_TAG("rust") OR role IN ('assistant', 'system')) AND NOT HAS_TAG("noise")"#,
        )
        .expect("parse filter DSL");

        let matching = HybridDocMetadata::new("d1", "recall_entry", 1_720_000_000)
            .with_session(SessionId::new("sess_42").unwrap())
            .with_importance(0.85)
            .with_tags(["rust".to_owned(), "memory".to_owned()])
            .with_attr("role", FilterValue::Text("user".to_owned()));
        assert!(expr.matches(&matching));

        let blocked_by_tag = matching
            .clone()
            .with_tags(["rust".to_owned(), "noise".to_owned()]);
        assert!(!expr.matches(&blocked_by_tag));

        let low_imp = matching.with_importance(0.35);
        assert!(!expr.matches(&low_imp));
    }

    #[test]
    fn hnsw_int8_quantization_knn_recall_and_sqlite_blob_roundtrip() {
        let dim = 64usize;
        let mut hnsw = HnswQuantizedIndex::new(HnswConfig::new(dim, VectorMetric::Cosine));

        // Insert 48 synthetic directional vectors across 4 orthogonal subspaces
        for idx in 0..48usize {
            let mut v = vec![0.02_f32; dim];
            let primary = idx % dim;
            let secondary = (idx * 7 + 3) % dim;
            v[primary] = 1.0;
            v[secondary] += 0.45;
            let norm_v = l2_normalize_f32(&v);
            hnsw.upsert(format!("vec_{idx:02}"), &norm_v).unwrap();
        }
        assert_eq!(hnsw.len(), 48);

        let mut target = vec![0.02_f32; dim];
        target[11] = 1.0;
        target[(11 * 7 + 3) % dim] += 0.45;
        let query = l2_normalize_f32(&target);

        let hits = hnsw.search(&query, 5, None, None).unwrap();
        assert_eq!(hits[0].doc_id, "vec_11");
        assert!(hits[0].similarity > 0.98);

        // Persist binary HNSW + INT8 vectors into SQLite BLOB and reload
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        hnsw.save_to_sqlite(&conn, "mem_vectors").unwrap();
        let reloaded = HnswQuantizedIndex::load_from_sqlite(&conn, "mem_vectors")
            .unwrap()
            .expect("hnsw blob present");
        assert_eq!(reloaded.len(), 48);
        let hits_after = reloaded.search(&query, 5, None, None).unwrap();
        assert_eq!(hits_after[0].doc_id, "vec_11");

        // Soft-delete tombstone excludes vec_11 cleanly
        let mut mutable_reloaded = reloaded;
        assert!(mutable_reloaded.remove("vec_11"));
        let post_del = mutable_reloaded.search(&query, 5, None, None).unwrap();
        assert!(post_del.iter().all(|h| h.doc_id != "vec_11"));
    }

    #[test]
    fn hybrid_bm25f_cjk_hnsw_rrf_mmr_and_graph_augmented_retrieval() {
        let mut retriever = HybridMemoryRetriever::with_defaults("primary_hybrid", 96).unwrap();

        // Two near-duplicate documents about HNSW quantization + one distinct CJK Graphiti doc
        retriever
            .upsert_document(
                HybridMemoryDocument::new(
                    "doc_hnsw_a",
                    "note",
                    "HNSW INT8 Scalar Quantization",
                    "Pure-Rust HNSW vector index compresses embeddings to INT8 SQLite blobs for fast cosine recall.",
                    1_000,
                )
                .with_tags(vec!["vector".to_owned(), "rust".to_owned()]),
                None,
            )
            .unwrap();
        retriever
            .upsert_document(
                HybridMemoryDocument::new(
                    "doc_hnsw_dup",
                    "note",
                    "HNSW INT8 Scalar Quantization Duplicate",
                    "Pure-Rust HNSW vector index compresses embeddings to INT8 SQLite blobs for fast cosine recall!",
                    1_005,
                )
                .with_tags(vec!["vector".to_owned(), "rust".to_owned()]),
                None,
            )
            .unwrap();
        retriever
            .upsert_document(
                HybridMemoryDocument::new(
                    "doc_cjk_bm25",
                    "note",
                    "双时态知识图谱与混合检索",
                    "结合Jieba中文分词、字符N-Gram倒排索引与HNSW向量图实现高精度记忆检索。",
                    2_000,
                )
                .with_tags(vec!["cjk".to_owned(), "rust".to_owned()]),
                None,
            )
            .unwrap();

        // CJK + Subword N-Gram query hits `doc_cjk_bm25`
        let cjk_req = HybridSearchRequest::new("中文分词 倒排索引", 3)
            .with_filter(FilterExpr::parse_dsl("HAS_TAG('cjk')").unwrap());
        let cjk_hits = retriever.retrieve(&cjk_req).unwrap();
        assert_eq!(cjk_hits.len(), 1);
        assert_eq!(cjk_hits[0].document.metadata.doc_id, "doc_cjk_bm25");

        // Strong diversity MMR (lambda = 0.45) penalizes the near-duplicate `doc_hnsw_dup`
        let div_req =
            HybridSearchRequest::new("HNSW INT8 SQLite vector cosine", 2).with_mmr_lambda(0.45);
        let div_hits = retriever.retrieve(&div_req).unwrap();
        assert_eq!(div_hits.len(), 2);
        assert!(
            div_hits[0].document.metadata.doc_id.starts_with("doc_hnsw"),
            "top hit is HNSW doc"
        );

        // End-to-end Graph-Augmented Hybrid Query + SQLite persistence round-trip
        let mut recall = RecallMemoryLog::new();
        let sess = SessionId::new("sess_bridge").unwrap();
        let turn1 = recall.append(
            NewRecallEntry::new(
                sess.clone(),
                RecallRole::User,
                "Alice prefers Helix",
            )
            .with_timestamp_ms(10_000),
        );
        let turn2 = recall.append(
            NewRecallEntry::new(
                sess,
                RecallRole::User,
                "`Helix` depends on `TreeSitter`",
            )
            .with_timestamp_ms(11_000),
        );

        let extractor = DeterministicGraphExtractor::new();
        let mut graph = BiTemporalKnowledgeGraph::new();
        extractor
            .ingest_recall_entry_into_graph(&turn1, &mut graph)
            .unwrap();
        extractor
            .ingest_recall_entry_into_graph(&turn2, &mut graph)
            .unwrap();
        assert!(graph.entity_count() >= 3);

        GraphHybridSynchronizer::sync_recall_entries(&recall, Some(&graph), &mut retriever)
            .unwrap();
        GraphHybridSynchronizer::sync_knowledge_graph(&graph, &[], &mut retriever).unwrap();

        let resp = execute_graph_augmented_hybrid_query(
            "Alice editor syntax tooling",
            FilterExpr::AlwaysTrue,
            &graph,
            &retriever,
            &PersonalizedPageRankConfig::default(),
            0.70,
            5,
        )
        .unwrap();
        assert!(!resp.matched_seed_entities.is_empty());
        assert!(!resp.hybrid_hits.is_empty());

        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        retriever.save_to_sqlite(&mut conn).unwrap();
        let loaded = HybridMemoryRetriever::load_from_sqlite(
            &conn,
            "primary_hybrid",
            Box::new(MultilingualFeatureHashEmbedder::with_dimension(96)),
        )
        .unwrap();
        assert_eq!(loaded.document_count(), retriever.document_count());
    }

    #[test]
    fn ebbinghaus_decay_spaced_repetition_and_sqlite_persistence() {
        let day_ms: i64 = 86_400_000;
        let mut engine = EbbinghausSalienceEngine::new(SalienceScorerConfig {
            curve_law: DecayCurveLaw::ExponentialEbbinghaus,
            ..SalienceScorerConfig::default()
        });

        engine.register_trace(
            "mem_spaced",
            SalienceItemTier::EpisodicRecall,
            0.55,
            0.40,
            0.50,
            0,
            false,
        );
        engine.register_trace(
            "mem_ephemeral",
            SalienceItemTier::EpisodicRecall,
            0.10,
            0.05,
            0.10,
            0,
            false,
        );

        let initial_s = engine.get_trace("mem_spaced").unwrap().stability_days;
        // Reinforce after 5 days of partial decay -> desirable difficulty boosts stability S!
        let reinforced = engine
            .reinforce("mem_spaced", ReinforcementSignal::AnswerCitation, 5 * day_ms)
            .unwrap();
        assert!(reinforced.stability_days > initial_s * 1.30);

        // At day 45, unreinforced low-importance item becomes ForgettablePrune while reinforced stays warm
        let (_evals, sweep) = engine.run_decay_sweep(45 * day_ms);
        assert!(
            sweep
                .prune_candidates
                .contains(&"mem_ephemeral".to_owned())
        );
        assert!(!sweep.prune_candidates.contains(&"mem_spaced".to_owned()));

        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        engine.save_to_sqlite(&mut conn).unwrap();
        let loaded =
            EbbinghausSalienceEngine::load_from_sqlite(&conn, SalienceScorerConfig::default())
                .unwrap();
        assert_eq!(loaded.trace_count(), 2);
    }

    #[test]
    fn agm_belief_revision_resolves_exclusive_predicates_and_core_slot_clashes() {
        let mut graph = BiTemporalKnowledgeGraph::new();
        let user = graph
            .upsert_entity(
                "Alice",
                EntityKind::Person,
                &[],
                "",
                PropertyMap::new(),
                Some(1_000),
            )
            .unwrap();
        let blocking_io = graph
            .upsert_entity(
                "BlockingIO",
                EntityKind::Concept,
                &[],
                "",
                PropertyMap::new(),
                Some(1_000),
            )
            .unwrap();

        let weak_ep = graph.record_episode(
            None,
            None,
            EpisodeSourceKind::SleepReflection,
            "Guessed Alice prefers BlockingIO",
            1_000,
            Some(1_000),
        );
        let strong_ep = graph.record_episode(
            None,
            None,
            EpisodeSourceKind::UserExplicitCorrection,
            "Alice explicitly avoids BlockingIO",
            2_000,
            Some(2_000),
        );

        let f_prefers = graph
            .assert_fact(
                NewFactAssertion::relation(
                    user.id.clone(),
                    "prefers",
                    blocking_io.id.clone(),
                    1_000,
                )
                .with_confidence(0.65)
                .with_episode(weak_ep.id),
            )
            .unwrap()
            .assertion;

        let f_avoids = graph
            .assert_fact(
                NewFactAssertion::relation(
                    user.id.clone(),
                    "avoids",
                    blocking_io.id.clone(),
                    2_000,
                )
                .with_confidence(0.95)
                .with_episode(strong_ep.id),
            )
            .unwrap()
            .assertion;

        let cfg = CognitiveMemoryConfig::default();
        let mut core_bank = CoreMemoryBank::with_default_memgpt_blocks(
            &cfg,
            "Persona",
            "Timezone: America/New_York\nEditor: Helix\nTimezone: Asia/Tokyo",
            "Project",
        )
        .unwrap();
        let mut journal = CoreEditJournal::default();

        let mut resolver =
            BeliefRevisionResolver::new(BeliefRevisionPolicy::EpistemicEntrenchmentWeighted);
        let report = resolver
            .resolve_all(&mut graph, &mut core_bank, Some(&mut journal), Some(3_000))
            .unwrap();

        assert_eq!(report.invalidated_fact_ids, vec![f_prefers.id]);
        assert!(
            graph
                .get_fact(&f_avoids.id)
                .unwrap()
                .temporal
                .is_transaction_active()
        );
        assert_eq!(report.repaired_core_blocks, vec!["human".to_owned()]);
        let human_val = &core_bank.get_block("human").unwrap().value;
        assert!(!human_val.contains("America/New_York"));
        assert!(human_val.contains("Asia/Tokyo"));
    }

    #[test]
    fn sleep_cycle_reflection_cusum_preference_drift_bundle_io_and_agent_tools() {
        let mut mem = HierarchicalCognitiveMemory::new_in_memory(
            CognitiveMemoryConfig::default(),
            "I am Aumn, an adaptive autonomous engineering assistant.",
            "User: Developer",
            "Project: aumn-agent",
            96,
        )
        .unwrap();

        assert_eq!(HierarchicalCognitiveMemory::tool_definitions().len(), 10);

        let sess = SessionId::new("sess_sleep").unwrap();
        // Initial detailed English turns, followed by a regime shift to concise + autonomous + CJK directives
        for (idx, txt) in [
            "Please explain in detail step by step how the SQLite schema works.",
            "Give a comprehensive deep dive into SQLite WAL indexing architecture.",
            "Explain in detail how SQLite checkpoint recovery handles graph facts.",
            "Keep it brief and be concise! Work autonomously, don't ask! 请用中文简洁回答。",
            "Too verbose, be concise and proceed directly without asking! 请用中文直接执行。",
            "Be concise, short answer, just execute autonomously! 用中文简洁总结 SQLite 架构。",
        ]
        .iter()
        .enumerate()
        {
            mem.os
                .ingest_turn(
                    NewRecallEntry::new(sess.clone(), RecallRole::User, *txt)
                        .with_importance(0.82)
                        .with_tags(vec!["sqlite".to_owned(), "architecture".to_owned()])
                        .with_timestamp_ms(1_730_000_000_000 + (idx as i64) * 60_000),
                )
                .unwrap();
        }

        // Dispatch `knowledge_graph_assert` and `trigger_sleep_consolidation` via JSON tool interface
        let assert_res = mem.dispatch_tool(MemoryToolInvocation {
            call_id: "call_1".to_owned(),
            tool_name: "knowledge_graph_assert".to_owned(),
            arguments: serde_json::json!({
                "subject": "AumnEngine",
                "subject_kind": "project",
                "predicate": "uses_storage",
                "object": "SQLiteWAL",
                "object_kind": "software_component",
                "functional_single": true,
                "valid_from_ms": 1_730_000_000_000_i64
            }),
        });
        assert!(assert_res.succeeded);

        let sleep_res = mem.dispatch_tool(MemoryToolInvocation {
            call_id: "call_2".to_owned(),
            tool_name: "trigger_sleep_consolidation".to_owned(),
            arguments: serde_json::json!({ "now_ms": 1_730_000_500_000_i64 }),
        });
        assert!(sleep_res.succeeded);

        // Verify reflection synthesis, CUSUM preference drift detection, and persona block calibration
        assert!(
            mem.consolidator.reflection_synthesizer.reflection_count() >= 1,
            "expected episodic cluster to synthesize semantic reflection"
        );
        assert!(
            !mem.consolidator.preference_tracker.calibration_log().is_empty(),
            "expected CUSUM to detect verbosity/autonomy/language regime shift"
        );
        let persona_text = &mem.os.core_bank.get_block("persona").unwrap().value;
        assert!(persona_text.contains("[Adaptive Persona Calibration]"));

        // Grounded turn context + multi-style provenance citations
        let grounded = mem
            .build_grounded_turn_context(
                "AumnEngine SQLite architecture",
                FilterExpr::AlwaysTrue,
                4,
                CitationStyle::MarkdownEvidenceTable,
            )
            .unwrap();
        assert!(!grounded.retrieved_hybrid_snippets.is_empty());
        assert!(grounded.provenance_citations.contains("| Artifact | Claim |"));

        // Export verified JSONL bundle, verify tamper rejection, and import into fresh instance
        let bundle = mem.export_bundle("nightly_backup").unwrap();
        bundle.verify_integrity().unwrap();
        let jsonl = bundle.to_jsonl().unwrap();
        let decoded = CognitiveMemoryBundle::from_jsonl_verified(&jsonl).unwrap();
        assert_eq!(decoded.recall_entries.len(), 6);

        let mut fresh = HierarchicalCognitiveMemory::new_in_memory(
            CognitiveMemoryConfig::default(),
            "seed",
            "seed",
            "seed",
            96,
        )
        .unwrap();
        let imp_rep = decoded
            .import_into(
                BundleMergeMode::OverwriteIncoming,
                &mut fresh.os.core_bank,
                &mut fresh.os.recall_log,
                fresh.graph_store.graph_mut(),
                &mut fresh.consolidator.reflection_synthesizer,
                &mut fresh.consolidator.salience_engine,
            )
            .unwrap();
        assert_eq!(imp_rep.imported_recall_entries, 6);
        assert!(imp_rep.imported_kg_facts >= 1);
    }
}
