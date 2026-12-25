//! End-to-End Sleep-Cycle Memory Consolidation & Persona Engine (`SleepCycleConsolidator`):
//! Orchestrates offline sleep-time consolidation across the entire Cognitive Memory hierarchy:
//! 1. Episodic-to-Graphiti extraction (`DeterministicGraphExtractor`) on new Recall episodes,
//! 2. AGM Contradiction Detection & Belief-Revision Resolution across KG edges and Core Memory,
//! 3. Episodic-to-Semantic Reflection Synthesis & Core Memory block insight promotion,
//! 4. Ebbinghaus Forgetting Curve decay sweep, graph centrality projection, and pruning/archival,
//! 5. User Preference Drift evaluation (`PreferenceDriftTracker`) & `persona` block calibration,
//! 6. Louvain Community Detection & `HybridMemoryRetriever` (BM25F + INT8 HNSW) index refresh.

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use super::VirtualContextMemoryOs;
use super::belief_revision::{BeliefRevisionReport, BeliefRevisionResolver};
use super::ebbinghaus_salience::{
    DecaySweepReport, EbbinghausSalienceEngine, SalienceItemTier,
};
use super::graph_analytics::{
    CommunityDetectionConfig, CommunityDetectionReport, detect_and_summarize_communities,
};
use super::graph_hybrid_bridge::{DeterministicGraphExtractor, GraphHybridSynchronizer};
use super::hybrid_retriever::{HybridMemoryDocument, HybridMemoryRetriever};
use super::preference_drift::{PersonaCalibrationEvent, PreferenceDriftTracker};
use super::reflection_synthesizer::{
    CoreInsightProposal, ReflectionSynthesizer, SemanticReflection,
};
use super::temporal_graph::BiTemporalKnowledgeGraph;
use super::types::{CognitiveMemoryError, RecallEntryId, TimeWindow, current_epoch_ms};

/// Policy knobs controlling an offline `SleepCycleConsolidator::run_sleep_cycle` pass.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SleepCycleConfig {
    /// Automatically apply high-confidence `CoreInsightProposal`s to `project`/`human` Core blocks.
    pub auto_apply_reflection_proposals: bool,
    /// Automatically calibrate the `persona` Core Memory block when preference axes cross threshold.
    pub auto_apply_persona_calibration: bool,
    /// Automatically remove `ForgettablePrune` items from `HybridMemoryRetriever`.
    pub prune_forgettable_from_hybrid_index: bool,
    /// Maximum reflection proposals appended per sleep cycle to preserve Core Memory headroom.
    pub max_core_proposals_applied: usize,
}

impl Default for SleepCycleConfig {
    fn default() -> Self {
        Self {
            auto_apply_reflection_proposals: true,
            auto_apply_persona_calibration: true,
            prune_forgettable_from_hybrid_index: true,
            max_core_proposals_applied: 4,
        }
    }
}

/// Comprehensive telemetry and audit report returned by `SleepCycleConsolidator::run_sleep_cycle`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SleepCycleReport {
    pub executed_at_ms: i64,
    pub episodes_extracted_to_kg: usize,
    pub facts_asserted_from_episodes: usize,
    pub belief_revision: BeliefRevisionReport,
    pub synthesized_reflections: Vec<SemanticReflection>,
    pub core_proposals_generated: Vec<CoreInsightProposal>,
    pub core_proposals_applied: usize,
    pub decay_sweep: DecaySweepReport,
    pub pruned_hybrid_doc_ids: Vec<String>,
    pub preference_events: Vec<PersonaCalibrationEvent>,
    pub persona_block_calibrated: bool,
    pub community_report: CommunityDetectionReport,
    pub hybrid_documents_indexed: usize,
}

/// Stateful Sleep-Cycle Consolidation Daemon uniting reflection synthesis, AGM belief revision,
/// Ebbinghaus decay & reinforcement, and CUSUM user preference drift tracking.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SleepCycleConsolidator {
    pub config: SleepCycleConfig,
    pub salience_engine: EbbinghausSalienceEngine,
    pub reflection_synthesizer: ReflectionSynthesizer,
    pub belief_resolver: BeliefRevisionResolver,
    pub preference_tracker: PreferenceDriftTracker,
    extracted_episode_entries: BTreeSet<RecallEntryId>,
    preference_processed_entries: BTreeSet<RecallEntryId>,
    sleep_cycles_completed: u64,
}

impl SleepCycleConsolidator {
    pub fn new(config: SleepCycleConfig) -> Self {
        Self {
            config,
            ..Self::default()
        }
    }

    pub fn sleep_cycles_completed(&self) -> u64 {
        self.sleep_cycles_completed
    }

    /// Executes a complete 6-phase Sleep-Cycle Memory Consolidation pass across `os`, `graph`,
    /// and `retriever` evaluated at `now_ms`.
    pub fn run_sleep_cycle(
        &mut self,
        os: &mut VirtualContextMemoryOs,
        graph: &mut BiTemporalKnowledgeGraph,
        retriever: &mut HybridMemoryRetriever,
        now_ms: Option<i64>,
    ) -> Result<SleepCycleReport, CognitiveMemoryError> {
        let ts_now = now_ms.unwrap_or_else(current_epoch_ms);
        let all_entries = os
            .recall_log
            .search_by_date(TimeWindow::unbounded(), None, usize::MAX / 2);

        // Phase 1: Extract structured entities & bi-temporal relational triples from new Recall turns
        let extractor = DeterministicGraphExtractor::new();
        let mut episodes_extracted_to_kg = 0usize;
        let mut facts_asserted_from_episodes = 0usize;

        for &entry in &all_entries {
            self.salience_engine.register_trace(
                format!("recall:{}", entry.id),
                SalienceItemTier::EpisodicRecall,
                entry.importance,
                0.35,
                entry.importance,
                entry.timestamp_ms,
                entry.residency == super::recall_log::ResidencyStatus::Pinned,
            );

            if self.extracted_episode_entries.insert(entry.id.clone()) {
                let summary = extractor.ingest_recall_entry_into_graph(entry, graph)?;
                episodes_extracted_to_kg += 1;
                facts_asserted_from_episodes += summary.asserted_fact_count;
            }
        }

        // Phase 2: User Preference Drift ingestion & adaptive `persona` block calibration
        let mut preference_events = Vec::new();
        for &entry in &all_entries {
            if self.preference_processed_entries.insert(entry.id.clone()) {
                let evs = self.preference_tracker.ingest_recall_turn(entry);
                preference_events.extend(evs);
            }
        }

        // Phase 3: Episodic-to-Semantic Reflection Synthesis
        let (synthesized_reflections, core_proposals_generated) = self
            .reflection_synthesizer
            .synthesize_from_episodes(&all_entries, graph, Some(ts_now))?;

        let mut core_proposals_applied = 0usize;
        if self.config.auto_apply_reflection_proposals {
            for prop in core_proposals_generated
                .iter()
                .take(self.config.max_core_proposals_applied)
            {
                if let Ok(block) = os.core_bank.get_block(&prop.target_block_label)
                    && !block.read_only
                    && !block.value.contains(&prop.insight_line)
                    && block.token_utilization() < 0.85
                    && os
                        .core_memory_append(&prop.target_block_label, &prop.insight_line, None)
                        .is_ok()
                {
                    core_proposals_applied += 1;
                }
            }
        }

        for refl in &synthesized_reflections {
            self.salience_engine.register_trace(
                format!("reflection:{}", refl.reflection_id),
                SalienceItemTier::SemanticReflection,
                refl.salience,
                0.50,
                refl.confidence,
                refl.synthesized_at_ms,
                false,
            );
            let doc = HybridMemoryDocument::new(
                format!("reflection:{}", refl.reflection_id),
                "semantic_reflection",
                format!("Reflection ({})", refl.category.as_str()),
                refl.statement.clone(),
                refl.synthesized_at_ms,
            )
            .with_tags(refl.theme_keywords.clone())
            .with_importance(refl.salience);
            retriever.upsert_document(doc, None)?;
        }

        // Phase 4: AGM Contradiction Detection & Belief-Revision Resolution (KG + Core Memory)
        let belief_revision = self.belief_resolver.resolve_all(
            graph,
            &mut os.core_bank,
            Some(&mut os.edit_journal),
            Some(ts_now),
        )?;

        let persona_block_calibrated = if self.config.auto_apply_persona_calibration {
            self.preference_tracker
                .apply_calibration_to_core_memory(&mut os.core_bank, Some(&mut os.edit_journal))?
        } else {
            false
        };

        // Phase 5: Project Knowledge Graph degree centrality onto Salience Traces & run Ebbinghaus sweep
        let max_deg = graph
            .list_entities()
            .iter()
            .map(|e| graph.incident_facts(&e.id, true).len())
            .max()
            .unwrap_or(1)
            .max(1) as f64;

        for fact in graph.list_facts() {
            if !fact.temporal.is_transaction_active() {
                continue;
            }
            let fid_key = format!("fact:{}", fact.id);
            self.salience_engine.register_trace(
                fid_key.clone(),
                SalienceItemTier::KnowledgeFact,
                fact.confidence,
                0.30,
                fact.confidence,
                fact.temporal.valid_from_ms,
                false,
            );
            let subj_deg = graph.incident_facts(&fact.subject_id, true).len() as f64;
            let _ = self
                .salience_engine
                .update_structural_centrality(&fid_key, (subj_deg / max_deg).clamp(0.0, 1.0));
        }

        let (_evaluations, decay_sweep) = self.salience_engine.run_decay_sweep(ts_now);

        // Phase 6: Louvain Community Detection + Hybrid BM25F/HNSW Index Refresh + Forgettable Pruning
        let community_report =
            detect_and_summarize_communities(graph, &CommunityDetectionConfig::default());

        GraphHybridSynchronizer::sync_recall_entries(&os.recall_log, Some(graph), retriever)?;
        GraphHybridSynchronizer::sync_knowledge_graph(
            graph,
            &community_report.communities,
            retriever,
        )?;

        // Remove invalidated facts from hybrid retriever so retracted beliefs don't pollute search
        for inv_id in &belief_revision.invalidated_fact_ids {
            retriever.remove_document(&format!("fact:{inv_id}"));
        }

        let mut pruned_hybrid_doc_ids = Vec::new();
        if self.config.prune_forgettable_from_hybrid_index {
            for item_id in &decay_sweep.prune_candidates {
                if retriever.remove_document(item_id) {
                    pruned_hybrid_doc_ids.push(item_id.clone());
                }
            }
        }

        self.sleep_cycles_completed = self.sleep_cycles_completed.saturating_add(1);

        Ok(SleepCycleReport {
            executed_at_ms: ts_now,
            episodes_extracted_to_kg,
            facts_asserted_from_episodes,
            belief_revision,
            synthesized_reflections,
            core_proposals_generated,
            core_proposals_applied,
            decay_sweep,
            pruned_hybrid_doc_ids,
            preference_events,
            persona_block_calibrated,
            community_report,
            hybrid_documents_indexed: retriever.document_count(),
        })
    }
}
