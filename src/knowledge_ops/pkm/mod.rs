//! Obsidian/Logseq-Compatible Second-Brain PKM & FSRS-5 Learning Engine.
//!
//! Unifies Markdown vault parsing, bidirectional backlink & PageRank/HITS graph
//! topology analysis, Map-of-Content (MOC) auto-organization, Zettelkasten
//! Folgezettel & unlinked-mention linking, flashcard extraction, and SQLite-backed
//! FSRS-5 spaced-repetition review scheduling.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use rusqlite::{Connection, params};
use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{KnowledgeOpsError, KnowledgeOpsResult};

pub mod flashcard_extractor;
pub mod fsrs;
pub mod markdown_parser;
pub mod moc_organizer;
pub mod study_scheduler;
pub mod vault_graph;
pub mod zettelkasten;

use flashcard_extractor::{CardId, ExtractedFlashcard, FlashcardExtractor, FlashcardExtractorConfig};
use fsrs::{
    CardPhase, Fsrs5Parameters, Fsrs5Scheduler, FsrsCardState, MemoryState, ReviewLogEntry,
    ReviewRating, SchedulerCalibrationReport, evaluate_review_calibration,
};
use markdown_parser::parse_markdown_note;
use moc_organizer::{InboxTriageSuggestion, MocAutoOrganizer, MocOrganizerConfig, SynthesizedMoc};
use study_scheduler::{
    DailyStudyQueue, LeechRemediationAlert, StudyQueuePlanner, StudySessionPolicy,
    WorkloadForecastDay,
};
use vault_graph::{VaultGraph, VaultTopologyReport};
use zettelkasten::{
    AtomicityAuditReport, FolgezettelId, SemanticLinkSuggestion, UnlinkedMention,
    ZettelkastenConfig, ZettelkastenLinker,
};

/// Configuration bundle for `SecondBrainEngine`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SecondBrainConfig {
    pub moc: MocOrganizerConfig,
    pub zettelkasten: ZettelkastenConfig,
    pub flashcards: FlashcardExtractorConfig,
    pub fsrs: Fsrs5Parameters,
    pub study_policy: StudySessionPolicy,
}

/// Summary metrics produced after synchronizing raw Markdown files into the Second Brain.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VaultSyncSummary {
    pub indexed_notes: usize,
    pub resolved_edges: usize,
    pub unresolved_targets: usize,
    pub active_flashcards: usize,
    pub newly_discovered_cards: usize,
    pub orphaned_cards_pruned: usize,
}

/// Durable SQLite store persisting FSRS-5 card memory states and longitudinal review telemetry.
pub struct PkmSqliteStore {
    conn: Connection,
}

impl PkmSqliteStore {
    pub fn open_in_memory() -> KnowledgeOpsResult<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    pub fn open_path(path: impl AsRef<Path>) -> KnowledgeOpsResult<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> KnowledgeOpsResult<()> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS pkm_fsrs_cards (
                card_id TEXT PRIMARY KEY,
                source_note_id TEXT NOT NULL,
                phase TEXT NOT NULL,
                stability REAL,
                difficulty REAL,
                scheduled_interval_days REAL NOT NULL,
                due_epoch_days REAL NOT NULL,
                last_review_epoch_days REAL,
                reps INTEGER NOT NULL,
                lapses INTEGER NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_pkm_cards_due
                ON pkm_fsrs_cards(due_epoch_days);

            CREATE TABLE IF NOT EXISTS pkm_review_logs (
                log_id INTEGER PRIMARY KEY AUTOINCREMENT,
                card_id TEXT NOT NULL,
                review_epoch_days REAL NOT NULL,
                rating INTEGER NOT NULL,
                phase_before TEXT NOT NULL,
                elapsed_days REAL NOT NULL,
                predicted_retrievability REAL NOT NULL,
                stability_after REAL NOT NULL,
                difficulty_after REAL NOT NULL,
                next_interval_days REAL NOT NULL
            );
            ",
        )?;
        Ok(())
    }

    pub fn upsert_card_state(
        &self,
        source_note_id: &str,
        state: &FsrsCardState,
    ) -> KnowledgeOpsResult<()> {
        let (stab, diff) = match state.memory {
            Some(m) => (Some(m.stability), Some(m.difficulty)),
            None => (None, None),
        };
        self.conn.execute(
            "
            INSERT INTO pkm_fsrs_cards (
                card_id, source_note_id, phase, stability, difficulty,
                scheduled_interval_days, due_epoch_days, last_review_epoch_days, reps, lapses
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
            ON CONFLICT(card_id) DO UPDATE SET
                source_note_id = excluded.source_note_id,
                phase = excluded.phase,
                stability = excluded.stability,
                difficulty = excluded.difficulty,
                scheduled_interval_days = excluded.scheduled_interval_days,
                due_epoch_days = excluded.due_epoch_days,
                last_review_epoch_days = excluded.last_review_epoch_days,
                reps = excluded.reps,
                lapses = excluded.lapses
            ",
            params![
                state.card_id,
                source_note_id,
                encode_phase(state.phase),
                stab,
                diff,
                state.scheduled_interval_days,
                state.due_epoch_days,
                state.last_review_epoch_days,
                state.reps as i64,
                state.lapses as i64,
            ],
        )?;
        Ok(())
    }

    pub fn append_review_log(&self, log: &ReviewLogEntry) -> KnowledgeOpsResult<()> {
        self.conn.execute(
            "
            INSERT INTO pkm_review_logs (
                card_id, review_epoch_days, rating, phase_before, elapsed_days,
                predicted_retrievability, stability_after, difficulty_after, next_interval_days
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
            ",
            params![
                log.card_id,
                log.review_epoch_days,
                log.rating as i64,
                encode_phase(log.phase_before),
                log.elapsed_days,
                log.predicted_retrievability,
                log.stability_after,
                log.difficulty_after,
                log.next_interval_days,
            ],
        )?;
        Ok(())
    }

    pub fn load_all_card_states(&self) -> KnowledgeOpsResult<BTreeMap<CardId, FsrsCardState>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT card_id, phase, stability, difficulty, scheduled_interval_days,
                   due_epoch_days, last_review_epoch_days, reps, lapses
            FROM pkm_fsrs_cards
            ",
        )?;
        let rows = stmt.query_map([], |row| {
            let stab: Option<f64> = row.get(2)?;
            let diff: Option<f64> = row.get(3)?;
            let memory = match (stab, diff) {
                (Some(s), Some(d)) => Some(MemoryState {
                    stability: s,
                    difficulty: d,
                }),
                _ => None,
            };
            let phase_str: String = row.get(1)?;
            Ok(FsrsCardState {
                card_id: row.get(0)?,
                phase: decode_phase(&phase_str),
                memory,
                scheduled_interval_days: row.get(4)?,
                due_epoch_days: row.get(5)?,
                last_review_epoch_days: row.get(6)?,
                reps: row.get::<_, i64>(7)? as u32,
                lapses: row.get::<_, i64>(8)? as u32,
            })
        })?;

        let mut map = BTreeMap::new();
        for r in rows {
            let st = r?;
            map.insert(st.card_id.clone(), st);
        }
        Ok(map)
    }

    pub fn load_all_review_logs(&self) -> KnowledgeOpsResult<Vec<ReviewLogEntry>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT card_id, review_epoch_days, rating, phase_before, elapsed_days,
                   predicted_retrievability, stability_after, difficulty_after, next_interval_days
            FROM pkm_review_logs
            ORDER BY log_id ASC
            ",
        )?;
        let rows = stmt.query_map([], |row| {
            let rating_i: i64 = row.get(2)?;
            let rating = match rating_i {
                1 => ReviewRating::Again,
                2 => ReviewRating::Hard,
                4 => ReviewRating::Easy,
                _ => ReviewRating::Good,
            };
            let phase_s: String = row.get(3)?;
            Ok(ReviewLogEntry {
                card_id: row.get(0)?,
                review_epoch_days: row.get(1)?,
                rating,
                phase_before: decode_phase(&phase_s),
                elapsed_days: row.get(4)?,
                predicted_retrievability: row.get(5)?,
                stability_after: row.get(6)?,
                difficulty_after: row.get(7)?,
                next_interval_days: row.get(8)?,
            })
        })?;

        let mut logs = Vec::new();
        for r in rows {
            logs.push(r?);
        }
        Ok(logs)
    }
}

fn encode_phase(phase: CardPhase) -> &'static str {
    match phase {
        CardPhase::New => "new",
        CardPhase::Learning => "learning",
        CardPhase::Review => "review",
        CardPhase::Relearning => "relearning",
    }
}

fn decode_phase(s: &str) -> CardPhase {
    match s {
        "learning" => CardPhase::Learning,
        "review" => CardPhase::Review,
        "relearning" => CardPhase::Relearning,
        _ => CardPhase::New,
    }
}

/// High-level Second-Brain PKM & FSRS-5 orchestrator.
pub struct SecondBrainEngine {
    pub graph: VaultGraph,
    pub moc_organizer: MocAutoOrganizer,
    pub zettelkasten: ZettelkastenLinker,
    pub card_extractor: FlashcardExtractor,
    pub scheduler: Fsrs5Scheduler,
    pub queue_planner: StudyQueuePlanner,
    pub cards_meta: BTreeMap<CardId, ExtractedFlashcard>,
    pub card_states: BTreeMap<CardId, FsrsCardState>,
    pub review_logs: Vec<ReviewLogEntry>,
    reviewed_siblings_by_day: BTreeMap<i64, BTreeSet<String>>,
    store: Option<PkmSqliteStore>,
}

impl SecondBrainEngine {
    pub fn new(config: SecondBrainConfig, store: Option<PkmSqliteStore>) -> KnowledgeOpsResult<Self> {
        let scheduler = Fsrs5Scheduler::new(config.fsrs)?;
        let (card_states, review_logs) = match &store {
            Some(s) => (s.load_all_card_states()?, s.load_all_review_logs()?),
            None => (BTreeMap::new(), Vec::new()),
        };

        Ok(Self {
            graph: VaultGraph::new(),
            moc_organizer: MocAutoOrganizer::new(config.moc),
            zettelkasten: ZettelkastenLinker::new(config.zettelkasten),
            card_extractor: FlashcardExtractor::new(config.flashcards),
            scheduler,
            queue_planner: StudyQueuePlanner::new(config.study_policy),
            cards_meta: BTreeMap::new(),
            card_states,
            review_logs,
            reviewed_siblings_by_day: BTreeMap::new(),
            store,
        })
    }

    /// Synchronizes a batch of `(vault_rel_path, raw_markdown)` files into the knowledge graph and FSRS deck.
    pub fn sync_markdown_files(
        &mut self,
        files: &[(&str, &str)],
        now_epoch_days: f64,
    ) -> KnowledgeOpsResult<VaultSyncSummary> {
        let mut parsed_notes = Vec::with_capacity(files.len());
        for &(rel_path, raw_md) in files {
            parsed_notes.push(parse_markdown_note(rel_path, raw_md)?);
        }

        self.graph = VaultGraph::from_notes(parsed_notes);
        let mut next_cards_meta = BTreeMap::new();
        let mut newly_discovered = 0usize;

        for (nid, note) in self.graph.notes() {
            for card in self.card_extractor.extract_from_note(nid, note) {
                if !self.card_states.contains_key(&card.card_id) {
                    let unseen = FsrsCardState::new_unseen(&card.card_id, now_epoch_days);
                    if let Some(ref s) = self.store {
                        s.upsert_card_state(nid, &unseen)?;
                    }
                    self.card_states.insert(card.card_id.clone(), unseen);
                    newly_discovered += 1;
                }
                next_cards_meta.insert(card.card_id.clone(), card);
            }
        }

        let before_count = self.cards_meta.len();
        let pruned = before_count
            .saturating_add(newly_discovered)
            .saturating_sub(next_cards_meta.len());
        self.cards_meta = next_cards_meta;

        let topo = self.graph.analyze_topology(5);
        Ok(VaultSyncSummary {
            indexed_notes: topo.total_notes,
            resolved_edges: topo.total_resolved_edges,
            unresolved_targets: topo.total_unresolved_targets,
            active_flashcards: self.cards_meta.len(),
            newly_discovered_cards: newly_discovered,
            orphaned_cards_pruned: pruned,
        })
    }

    pub fn topology_report(&self, top_k: usize) -> VaultTopologyReport {
        self.graph.analyze_topology(top_k)
    }

    pub fn auto_organize_mocs(&self) -> (Vec<SynthesizedMoc>, Vec<InboxTriageSuggestion>) {
        let mocs = self.moc_organizer.generate_mocs(&self.graph);
        let triage = self.moc_organizer.triage_unfiled_notes(&self.graph, &mocs);
        (mocs, triage)
    }

    pub fn zettelkasten_analysis(
        &self,
        note_id: &str,
        folgezettel: Option<&FolgezettelId>,
    ) -> (
        Vec<UnlinkedMention>,
        Vec<SemanticLinkSuggestion>,
        Option<AtomicityAuditReport>,
    ) {
        let mentions = self.zettelkasten.find_unlinked_mentions(&self.graph, note_id);
        let semantic = self.zettelkasten.suggest_semantic_links(&self.graph, note_id, 5);
        let atomicity = self
            .zettelkasten
            .audit_atomicity(&self.graph, note_id, folgezettel);
        (mentions, semantic, atomicity)
    }

    pub fn daily_study_queue(&self, now_epoch_days: f64) -> DailyStudyQueue {
        let day_bucket = now_epoch_days.floor() as i64;
        let empty = BTreeSet::new();
        let seen_siblings = self
            .reviewed_siblings_by_day
            .get(&day_bucket)
            .unwrap_or(&empty);
        self.queue_planner.build_daily_queue(
            &self.scheduler,
            &self.cards_meta,
            &self.card_states,
            seen_siblings,
            now_epoch_days,
        )
    }

    /// Grades a flashcard review with FSRS-5, persists updated memory state & telemetry log,
    /// and records its sibling group for same-day sibling burying.
    pub fn record_card_review(
        &mut self,
        card_id: &str,
        rating: ReviewRating,
        now_epoch_days: f64,
    ) -> KnowledgeOpsResult<(FsrsCardState, ReviewLogEntry)> {
        let meta = self
            .cards_meta
            .get(card_id)
            .ok_or_else(|| KnowledgeOpsError::NotFound {
                kind: "Flashcard",
                id: card_id.to_string(),
            })?;

        let current = self
            .card_states
            .get(card_id)
            .cloned()
            .unwrap_or_else(|| FsrsCardState::new_unseen(card_id, now_epoch_days));

        let (updated, log) = self.scheduler.apply_review(&current, rating, now_epoch_days);
        if let Some(ref s) = self.store {
            s.upsert_card_state(&meta.source_note_id, &updated)?;
            s.append_review_log(&log)?;
        }

        let day_bucket = now_epoch_days.floor() as i64;
        self.reviewed_siblings_by_day
            .entry(day_bucket)
            .or_default()
            .insert(meta.sibling_group_id.clone());

        self.card_states.insert(card_id.to_string(), updated.clone());
        self.review_logs.push(log.clone());
        Ok((updated, log))
    }

    pub fn detect_leeches(&self) -> Vec<LeechRemediationAlert> {
        self.queue_planner
            .detect_leeches(&self.cards_meta, &self.card_states)
    }

    pub fn forecast_workload(
        &self,
        start_epoch_days: f64,
        horizon_days: usize,
    ) -> Vec<WorkloadForecastDay> {
        self.queue_planner.forecast_workload(
            &self.scheduler,
            &self.cards_meta,
            &self.card_states,
            start_epoch_days,
            horizon_days,
        )
    }

    pub fn calibration_report(&self) -> SchedulerCalibrationReport {
        evaluate_review_calibration(&self.review_logs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_to_end_second_brain_syncs_vault_builds_mocs_and_persists_fsrs_reviews() {
        let store = PkmSqliteStore::open_in_memory().expect("sqlite");
        let mut engine = SecondBrainEngine::new(SecondBrainConfig::default(), Some(store))
            .expect("engine");

        let files = [
            (
                "systems/raft.md",
                "---\ntitle: Raft Consensus\ntags: [systems/consensus]\n---\nUses [[Quorum Intersection]].\n- Raft election safety :: At most one leader per term",
            ),
            (
                "systems/quorum.md",
                "---\ntitle: Quorum Intersection\ntags: [systems/consensus]\n---\nAny two majorities overlap in at least one node.\n- Quorum ::: Majority subset of replicas",
            ),
        ];

        let summary = engine.sync_markdown_files(&files, 20_000.0).expect("sync");
        assert_eq!(summary.indexed_notes, 2);
        assert_eq!(summary.resolved_edges, 1);
        assert_eq!(summary.active_flashcards, 3);

        let (mocs, _) = engine.auto_organize_mocs();
        assert_eq!(mocs.len(), 1);

        let q = engine.daily_study_queue(20_000.0);
        assert_eq!(q.ordered_queue.len(), 2); // 1 basic + 1 of the 2 bidirectional siblings!

        let first_cid = q.ordered_queue[0].card_id.clone();
        let (updated, _) = engine
            .record_card_review(&first_cid, ReviewRating::Good, 20_000.0)
            .expect("review");
        assert!(updated.due_epoch_days > 20_000.0);
    }
}
