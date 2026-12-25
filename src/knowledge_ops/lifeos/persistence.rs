//! Durable SQLite Repository for Personal LifeOS & Executive Assistant State.
//!
//! Persists Personal CRM contacts & interaction histories, `CommitmentLedger`
//! records, `Objective` / `KeyResult` hierarchies, and generated executive
//! OKR reviews with transactional integrity.

use std::path::Path;

use rusqlite::{Connection, OptionalExtension, params};

use crate::knowledge_ops::{
    KnowledgeOpsResult,
    lifeos::{
        commitment_ledger::CommitmentRecord,
        okr_synthesizer::{ExecutiveOkrReview, Objective},
        personal_crm::{ContactProfile, InteractionTouchpoint},
    },
};

/// SQLite persistence layer backing `ExecutiveLifeOsEngine`.
pub struct LifeOsSqliteStore {
    conn: Connection,
}

impl LifeOsSqliteStore {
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
            CREATE TABLE IF NOT EXISTS lifeos_contacts (
                contact_id TEXT PRIMARY KEY,
                full_name TEXT NOT NULL,
                tier TEXT NOT NULL,
                profile_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS lifeos_interactions (
                interaction_id TEXT PRIMARY KEY,
                contact_id TEXT NOT NULL,
                timestamp_epoch_secs INTEGER NOT NULL,
                touchpoint_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_lifeos_interactions_contact
                ON lifeos_interactions(contact_id, timestamp_epoch_secs);

            CREATE TABLE IF NOT EXISTS lifeos_commitments (
                commitment_id TEXT PRIMARY KEY,
                direction TEXT NOT NULL,
                counterparty_id TEXT NOT NULL,
                status TEXT NOT NULL,
                due_epoch_secs INTEGER,
                record_json TEXT NOT NULL
            );

            CREATE INDEX IF NOT EXISTS idx_lifeos_commitments_counterparty
                ON lifeos_commitments(counterparty_id);

            CREATE TABLE IF NOT EXISTS lifeos_objectives (
                objective_id TEXT PRIMARY KEY,
                horizon_label TEXT NOT NULL,
                strategic_weight REAL NOT NULL,
                objective_json TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS lifeos_okr_reviews (
                review_id TEXT PRIMARY KEY,
                review_cadence TEXT NOT NULL,
                generated_at_epoch_secs INTEGER NOT NULL,
                portfolio_score REAL NOT NULL,
                review_json TEXT NOT NULL,
                review_markdown TEXT NOT NULL
            );
            ",
        )?;
        Ok(())
    }

    pub fn upsert_contact(&self, contact: &ContactProfile) -> KnowledgeOpsResult<()> {
        let json = serde_json::to_string(contact)?;
        self.conn.execute(
            "
            INSERT INTO lifeos_contacts (contact_id, full_name, tier, profile_json)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(contact_id) DO UPDATE SET
                full_name = excluded.full_name,
                tier = excluded.tier,
                profile_json = excluded.profile_json
            ",
            params![
                contact.contact_id,
                contact.full_name,
                format!("{:?}", contact.tier),
                json,
            ],
        )?;
        Ok(())
    }

    pub fn load_contacts(&self) -> KnowledgeOpsResult<Vec<ContactProfile>> {
        let mut stmt = self
            .conn
            .prepare("SELECT profile_json FROM lifeos_contacts ORDER BY contact_id ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn upsert_interaction(&self, tp: &InteractionTouchpoint) -> KnowledgeOpsResult<()> {
        let json = serde_json::to_string(tp)?;
        self.conn.execute(
            "
            INSERT INTO lifeos_interactions (interaction_id, contact_id, timestamp_epoch_secs, touchpoint_json)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(interaction_id) DO UPDATE SET
                timestamp_epoch_secs = excluded.timestamp_epoch_secs,
                touchpoint_json = excluded.touchpoint_json
            ",
            params![
                tp.interaction_id,
                tp.contact_id,
                tp.timestamp_epoch_secs,
                json,
            ],
        )?;
        Ok(())
    }

    pub fn load_interactions(&self) -> KnowledgeOpsResult<Vec<InteractionTouchpoint>> {
        let mut stmt = self.conn.prepare(
            "SELECT touchpoint_json FROM lifeos_interactions ORDER BY timestamp_epoch_secs ASC",
        )?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn upsert_commitment(&self, rec: &CommitmentRecord) -> KnowledgeOpsResult<()> {
        let json = serde_json::to_string(rec)?;
        self.conn.execute(
            "
            INSERT INTO lifeos_commitments (
                commitment_id, direction, counterparty_id, status, due_epoch_secs, record_json
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(commitment_id) DO UPDATE SET
                status = excluded.status,
                due_epoch_secs = excluded.due_epoch_secs,
                record_json = excluded.record_json
            ",
            params![
                rec.commitment_id,
                format!("{:?}", rec.direction),
                rec.counterparty_id,
                format!("{:?}", rec.status),
                rec.due_epoch_secs,
                json,
            ],
        )?;
        Ok(())
    }

    pub fn load_commitments(&self) -> KnowledgeOpsResult<Vec<CommitmentRecord>> {
        let mut stmt = self
            .conn
            .prepare("SELECT record_json FROM lifeos_commitments ORDER BY commitment_id ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn upsert_objective(&self, obj: &Objective) -> KnowledgeOpsResult<()> {
        let json = serde_json::to_string(obj)?;
        self.conn.execute(
            "
            INSERT INTO lifeos_objectives (objective_id, horizon_label, strategic_weight, objective_json)
            VALUES (?1, ?2, ?3, ?4)
            ON CONFLICT(objective_id) DO UPDATE SET
                horizon_label = excluded.horizon_label,
                strategic_weight = excluded.strategic_weight,
                objective_json = excluded.objective_json
            ",
            params![obj.objective_id, obj.horizon_label, obj.strategic_weight, json],
        )?;
        Ok(())
    }

    pub fn load_objectives(&self) -> KnowledgeOpsResult<Vec<Objective>> {
        let mut stmt = self
            .conn
            .prepare("SELECT objective_json FROM lifeos_objectives ORDER BY objective_id ASC")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(serde_json::from_str(&r?)?);
        }
        Ok(out)
    }

    pub fn save_okr_review(
        &self,
        review_id: &str,
        review: &ExecutiveOkrReview,
    ) -> KnowledgeOpsResult<()> {
        let json = serde_json::to_string(review)?;
        self.conn.execute(
            "
            INSERT INTO lifeos_okr_reviews (
                review_id, review_cadence, generated_at_epoch_secs,
                portfolio_score, review_json, review_markdown
            ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)
            ON CONFLICT(review_id) DO UPDATE SET
                portfolio_score = excluded.portfolio_score,
                review_json = excluded.review_json,
                review_markdown = excluded.review_markdown
            ",
            params![
                review_id,
                review.review_cadence,
                review.generated_at_epoch_secs,
                review.portfolio_completion_score,
                json,
                review.markdown,
            ],
        )?;
        Ok(())
    }

    pub fn load_okr_review(&self, review_id: &str) -> KnowledgeOpsResult<Option<ExecutiveOkrReview>> {
        let json_opt: Option<String> = self
            .conn
            .query_row(
                "SELECT review_json FROM lifeos_okr_reviews WHERE review_id = ?1",
                params![review_id],
                |r| r.get(0),
            )
            .optional()?;
        match json_opt {
            Some(j) => Ok(Some(serde_json::from_str(&j)?)),
            None => Ok(None),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;
    use crate::knowledge_ops::lifeos::personal_crm::RelationshipTier;

    #[test]
    fn roundtrips_crm_contacts_through_sqlite() {
        let store = LifeOsSqliteStore::open_in_memory().expect("in-memory sqlite");
        store
            .upsert_contact(&ContactProfile {
                contact_id: "c1".into(),
                full_name: "Ada Lovelace".into(),
                organization: Some("Analytical Engine Lab".into()),
                role_title: Some("Chief Architect".into()),
                timezone_iana: Some("Europe/London".into()),
                tier: RelationshipTier::InnerCircle,
                custom_cadence_days: Some(7.0),
                strategic_tags: BTreeSet::new(),
                personal_context_notes: Vec::new(),
            })
            .expect("save contact");

        let loaded = store.load_contacts().expect("load contacts");
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].full_name, "Ada Lovelace");
    }
}
