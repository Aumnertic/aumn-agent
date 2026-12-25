//! Durable SQLite Persistence & Cross-Session Evidence Cache for Deep Research.
//!
//! Stores completed or in-progress research sessions, serialized `QuestionTree`
//! graphs, retrieved `SourceDocument`s with credibility scores, corroborated
//! claim clusters, contradiction adjudications, and verified executive reports
//! so follow-up inquiries can reuse verified primary evidence spans.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

use crate::knowledge_ops::{
    KnowledgeOpsResult,
    research::{
        claim_extractor::CorroboratedClaimCluster,
        credibility::{CredibilityProfile, SourceDocument},
        question_tree::QuestionTree,
        report_synthesizer::ExecutiveResearchReport,
    },
};

/// Lightweight summary row returned when listing or searching historical research sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StoredSessionSummary {
    pub session_id: String,
    pub objective: String,
    pub overall_confidence: f64,
    pub completion_ratio: f64,
    pub document_count: usize,
    pub finding_count: usize,
    pub unresolved_disputes: usize,
    pub created_epoch_secs: i64,
}

/// Cached document hit retrieved across historical research sessions.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CachedEvidenceRecord {
    pub doc: SourceDocument,
    pub credibility_score: f64,
    pub syndication_cluster_id: String,
}

/// SQLite-backed persistence store for Deep Research sessions and verified evidence.
pub struct ResearchSqliteStore {
    conn: Connection,
}

impl ResearchSqliteStore {
    /// Opens an in-memory SQLite research repository (ideal for ephemeral sessions & unit tests).
    pub fn open_in_memory() -> KnowledgeOpsResult<Self> {
        let conn = Connection::open_in_memory()?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    /// Opens or initializes a file-backed SQLite research repository at `path`.
    pub fn open_path(path: impl AsRef<Path>) -> KnowledgeOpsResult<Self> {
        let conn = Connection::open(path)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let store = Self { conn };
        store.init_schema()?;
        Ok(store)
    }

    fn init_schema(&self) -> KnowledgeOpsResult<()> {
        self.conn.execute_batch(
            "
            CREATE TABLE IF NOT EXISTS research_sessions (
                session_id TEXT PRIMARY KEY,
                objective TEXT NOT NULL,
                overall_confidence REAL NOT NULL,
                completion_ratio REAL NOT NULL,
                document_count INTEGER NOT NULL,
                finding_count INTEGER NOT NULL,
                unresolved_disputes INTEGER NOT NULL,
                question_tree_json TEXT NOT NULL,
                report_json TEXT NOT NULL,
                report_markdown TEXT NOT NULL,
                created_epoch_secs INTEGER NOT NULL
            );

            CREATE TABLE IF NOT EXISTS research_documents (
                doc_id TEXT PRIMARY KEY,
                url TEXT NOT NULL,
                title TEXT NOT NULL,
                root_domain TEXT NOT NULL,
                author TEXT,
                published_epoch_days INTEGER,
                venue_hint TEXT,
                raw_text TEXT NOT NULL,
                credibility_score REAL NOT NULL,
                syndication_cluster_id TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_research_docs_domain
                ON research_documents(root_domain);

            CREATE TABLE IF NOT EXISTS research_claim_clusters (
                cluster_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                subject_key TEXT NOT NULL,
                canonical_statement TEXT NOT NULL,
                posterior_confidence REAL NOT NULL,
                independent_source_count INTEGER NOT NULL,
                cluster_json TEXT NOT NULL,
                FOREIGN KEY(session_id) REFERENCES research_sessions(session_id) ON DELETE CASCADE
            );

            CREATE INDEX IF NOT EXISTS idx_research_clusters_session
                ON research_claim_clusters(session_id);
            ",
        )?;
        Ok(())
    }

    /// Atomically persists a completed research session, its documents, claim clusters, and report.
    #[allow(clippy::too_many_arguments)]
    pub fn save_session(
        &mut self,
        session_id: &str,
        created_epoch_secs: i64,
        tree: &QuestionTree,
        documents: &[SourceDocument],
        credibility_map: &std::collections::BTreeMap<String, CredibilityProfile>,
        clusters: &[CorroboratedClaimCluster],
        unresolved_disputes: usize,
        report: &ExecutiveResearchReport,
    ) -> KnowledgeOpsResult<()> {
        let tree_json = serde_json::to_string(tree)?;
        let report_json = serde_json::to_string(report)?;

        let tx = self.conn.transaction()?;
        tx.execute(
            "
            INSERT INTO research_sessions (
                session_id, objective, overall_confidence, completion_ratio,
                document_count, finding_count, unresolved_disputes,
                question_tree_json, report_json, report_markdown, created_epoch_secs
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
            ON CONFLICT(session_id) DO UPDATE SET
                overall_confidence = excluded.overall_confidence,
                completion_ratio = excluded.completion_ratio,
                document_count = excluded.document_count,
                finding_count = excluded.finding_count,
                unresolved_disputes = excluded.unresolved_disputes,
                question_tree_json = excluded.question_tree_json,
                report_json = excluded.report_json,
                report_markdown = excluded.report_markdown
            ",
            params![
                session_id,
                report.objective,
                report.overall_confidence,
                report.subquestion_completion_ratio,
                documents.len() as i64,
                report.key_findings.len() as i64,
                unresolved_disputes as i64,
                tree_json,
                report_json,
                report.markdown,
                created_epoch_secs,
            ],
        )?;

        for doc in documents {
            let (cred_score, syn_id) = credibility_map
                .get(&doc.doc_id)
                .map(|p| (p.composite_score, p.syndication_cluster_id.clone()))
                .unwrap_or((0.50, doc.doc_id.clone()));

            tx.execute(
                "
                INSERT INTO research_documents (
                    doc_id, url, title, root_domain, author, published_epoch_days,
                    venue_hint, raw_text, credibility_score, syndication_cluster_id
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)
                ON CONFLICT(doc_id) DO UPDATE SET
                    credibility_score = excluded.credibility_score,
                    syndication_cluster_id = excluded.syndication_cluster_id
                ",
                params![
                    doc.doc_id,
                    doc.url,
                    doc.title,
                    doc.root_domain(),
                    doc.author,
                    doc.published_epoch_days,
                    doc.venue_hint,
                    doc.raw_text,
                    cred_score,
                    syn_id,
                ],
            )?;
        }

        tx.execute(
            "DELETE FROM research_claim_clusters WHERE session_id = ?1",
            params![session_id],
        )?;

        for cl in clusters {
            let cl_json = serde_json::to_string(cl)?;
            tx.execute(
                "
                INSERT INTO research_claim_clusters (
                    cluster_id, session_id, subject_key, canonical_statement,
                    posterior_confidence, independent_source_count, cluster_json
                ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                ",
                params![
                    cl.cluster_id,
                    session_id,
                    cl.subject_key,
                    cl.canonical_statement,
                    cl.posterior_confidence,
                    cl.independent_syndication_clusters.len() as i64,
                    cl_json,
                ],
            )?;
        }

        tx.commit()?;
        Ok(())
    }

    /// Loads a previously saved `ExecutiveResearchReport` by `session_id`.
    pub fn load_report(&self, session_id: &str) -> KnowledgeOpsResult<Option<ExecutiveResearchReport>> {
        let json_opt: Option<String> = self
            .conn
            .query_row(
                "SELECT report_json FROM research_sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;

        match json_opt {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    /// Loads the serialized `QuestionTree` for `session_id`.
    pub fn load_question_tree(&self, session_id: &str) -> KnowledgeOpsResult<Option<QuestionTree>> {
        let json_opt: Option<String> = self
            .conn
            .query_row(
                "SELECT question_tree_json FROM research_sessions WHERE session_id = ?1",
                params![session_id],
                |row| row.get(0),
            )
            .optional()?;

        match json_opt {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }

    /// Lists stored research sessions ordered by recency descending.
    pub fn list_recent_sessions(&self, limit: usize) -> KnowledgeOpsResult<Vec<StoredSessionSummary>> {
        let mut stmt = self.conn.prepare(
            "
            SELECT session_id, objective, overall_confidence, completion_ratio,
                   document_count, finding_count, unresolved_disputes, created_epoch_secs
            FROM research_sessions
            ORDER BY created_epoch_secs DESC
            LIMIT ?1
            ",
        )?;
        let rows = stmt.query_map(params![limit as i64], |row| {
            Ok(StoredSessionSummary {
                session_id: row.get(0)?,
                objective: row.get(1)?,
                overall_confidence: row.get(2)?,
                completion_ratio: row.get(3)?,
                document_count: row.get::<_, i64>(4)? as usize,
                finding_count: row.get::<_, i64>(5)? as usize,
                unresolved_disputes: row.get::<_, i64>(6)? as usize,
                created_epoch_secs: row.get(7)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Searches cached documents across all prior research sessions matching `keyword`
    /// with credibility `>= min_credibility`.
    pub fn search_cached_documents(
        &self,
        keyword: &str,
        min_credibility: f64,
        limit: usize,
    ) -> KnowledgeOpsResult<Vec<CachedEvidenceRecord>> {
        let pattern = format!("%{}%", keyword.trim());
        let mut stmt = self.conn.prepare(
            "
            SELECT doc_id, url, title, author, published_epoch_days, venue_hint,
                   raw_text, credibility_score, syndication_cluster_id
            FROM research_documents
            WHERE credibility_score >= ?1
              AND (title LIKE ?2 OR raw_text LIKE ?2)
            ORDER BY credibility_score DESC
            LIMIT ?3
            ",
        )?;
        let rows = stmt.query_map(params![min_credibility, pattern, limit as i64], |row| {
            Ok(CachedEvidenceRecord {
                doc: SourceDocument {
                    doc_id: row.get(0)?,
                    url: row.get(1)?,
                    title: row.get(2)?,
                    author: row.get(3)?,
                    published_epoch_days: row.get(4)?,
                    venue_hint: row.get(5)?,
                    raw_text: row.get(6)?,
                },
                credibility_score: row.get(7)?,
                syndication_cluster_id: row.get(8)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeMap;
    use crate::knowledge_ops::research::{
        citation_grounder::{CitationBibliography, GroundingVerificationReport},
        credibility::SourceCredibilityScorer,
        question_tree::DecomposerConfig,
    };

    #[test]
    fn roundtrips_session_report_tree_and_cached_documents() {
        let mut store = ResearchSqliteStore::open_in_memory().expect("in-memory sqlite");
        let tree = QuestionTree::decompose(
            "Assess Rust async runtime tail latency",
            DecomposerConfig::default(),
        )
        .expect("tree");

        let doc = SourceDocument::new(
            "https://tokio.rs/docs/runtime-scheduling",
            "Tokio Work-Stealing Scheduler",
            "Tokio multi-threaded work-stealing scheduler maintains p99 task wake latency below 0.8 ms.",
        );
        let scorer = SourceCredibilityScorer::default();
        let (cred_map, _) = scorer.evaluate_corpus(std::slice::from_ref(&doc));

        let dummy_report = ExecutiveResearchReport {
            objective: tree.root().prompt.clone(),
            overall_confidence: 0.84,
            subquestion_completion_ratio: 1.0,
            key_findings: Vec::new(),
            quantitative_table: Vec::new(),
            disputed_claims: Vec::new(),
            open_knowledge_gaps: Vec::new(),
            bibliography: CitationBibliography::new(),
            grounding_audit: GroundingVerificationReport {
                total_factual_sentences: 0,
                grounded_sentences: 0,
                ungrounded_sentences: 0,
                citation_precision: 1.0,
                sentence_grounding_rate: 1.0,
                audits: Vec::new(),
            },
            markdown: "# Report".into(),
        };

        store
            .save_session(
                "sess-001",
                1_766_000_000,
                &tree,
                std::slice::from_ref(&doc),
                &cred_map,
                &[],
                0,
                &dummy_report,
            )
            .expect("save");

        let loaded = store.load_report("sess-001").expect("load").expect("present");
        assert!((loaded.overall_confidence - 0.84).abs() < 1e-6);

        let summaries = store.list_recent_sessions(10).expect("list");
        assert_eq!(summaries.len(), 1);
        assert_eq!(summaries[0].document_count, 1);

        let hits = store
            .search_cached_documents("work-stealing", 0.50, 5)
            .expect("search");
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].doc.doc_id, doc.doc_id);
        let _ = BTreeMap::<String, String>::new();
    }
}
